//! Whole vaults against a stand-in for GitHub that loses connections, limits
//! requests and lets other computers get in first.

mod common;
#[path = "common/github.rs"]
mod github;

use std::{path::PathBuf, sync::Arc};

use common::Rng;
use github::{Asset, Fault, GitHub, Keychain, Release, repository};
use vault_core::{
    Error,
    batch::{Batch, Queued, ReadSeek, Source, Stamp},
    download::Wanted,
    github::pace::{Cancel, Clock},
    github::repo::RepoInfo,
    index::{Change, Entry, File},
    layout::BLOCK_DATA,
    read,
    storage::{DEFAULT_LIMIT, Fill, HOME, Split},
    vault::{Found, Known, Progress, TransferResult, Unlock, UploadOptions, Vault},
};

const MIB: usize = BLOCK_DATA as usize;

struct Memory(Arc<Vec<u8>>);

impl Source for Memory {
    fn stamp(&self) -> std::io::Result<Stamp> {
        Ok(Stamp {
            size: self.0.len() as u64,
            modified: 1,
        })
    }
    fn open(&self) -> std::io::Result<Box<dyn ReadSeek>> {
        Ok(Box::new(std::io::Cursor::new(self.0.to_vec())))
    }
}

/// Files packed into assets of at most 1 MiB.
fn batch(files: &[(&str, &[u8])]) -> Batch {
    let files = files.iter().map(|(path, data)| {
        let source: Box<dyn Source> = Box::new(Memory(Arc::new(data.to_vec())));
        ((*path).to_owned(), source)
    });
    Batch::new(files.collect(), 1)
}

fn upload_with(vault: &mut Vault, files: &[(&str, &[u8])], at_once: usize) -> TransferResult {
    let options = UploadOptions {
        at_once,
        now: 5,
        cancel: Cancel::default(),
    };
    vault.upload(&batch(files), options, &Progress::default())
}

fn upload(vault: &mut Vault, files: &[(&str, &[u8])]) {
    let result = upload_with(vault, files, 2);
    assert_eq!(result.stopped, None);
    assert!(result.failures.is_empty());
}

/// An empty folder standing for one computer's cache.
fn computer(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("computers")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn create(github: &GitHub, name: &str) -> Vault {
    Vault::create(github.repo(), &computer(name), "pass")
        .unwrap()
        .0
}

fn open(github: &GitHub, dir: &std::path::Path) -> Result<Vault, Error> {
    Vault::open(github.repo(), dir, Unlock::Passphrase("pass"))
}

fn file(vault: &Vault, path: &str) -> File {
    match vault.index().get(path) {
        Some(Entry::File(file)) => file.clone(),
        other => panic!("{path}: {other:?}"),
    }
}

fn contents(vault: &Vault, path: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let file = file(vault, path);
    read::read_file(
        vault.store(),
        vault.master(),
        vault.index(),
        &file,
        &mut out,
    )
    .unwrap();
    out
}

fn paths(vault: &Vault) -> Vec<&str> {
    vault.index().entries().map(|(p, _)| p).collect()
}

#[test]
fn signing_in_waits_for_approval_and_renews_itself() {
    let github = GitHub::start();
    let keychain = Keychain::default();
    let client = github.client(&keychain);
    assert_eq!(client.repositories().err(), Some(Error::SignedOut));

    let code = client.auth().start_login().unwrap();
    assert_eq!(code.user_code, "ABCD-1234");
    github.state().pending = vec![
        "authorization_pending",
        "slow_down",
        "authorization_pending",
    ];
    let start = github.clock.now();
    client
        .auth()
        .finish_login(&code, &Cancel::default())
        .unwrap();
    // Two waits of 5 seconds, then two of 10 after being told to slow down.
    assert!(github.clock.now() - start >= 30_000);
    assert_eq!(client.repositories().unwrap()[0].full_name, "me/vault");

    // Renewed when it expires, and saved for the next run.
    github.clock.sleep(std::time::Duration::from_secs(8 * 3600));
    client.repositories().unwrap();
    assert_eq!(github.state().access, 2);
    let restarted = github.client(&keychain);
    restarted.repositories().unwrap();
    assert_eq!(github.state().access, 2);

    // Renewed when GitHub refuses it early.
    github.fail(
        "GET /user/installations",
        Fault::Reply(401, vec![], "Bad credentials"),
    );
    restarted.repositories().unwrap();
    assert_eq!(github.state().access, 3);

    // The first client's refresh token has been used up by the second.
    assert_eq!(client.repositories().err(), Some(Error::SignedOut));
}

#[test]
fn a_refused_login_is_reported() {
    let github = GitHub::start();
    let client = github.client(&Keychain::default());
    let code = client.auth().start_login().unwrap();
    github.state().pending = vec!["access_denied"];
    let result = client.auth().finish_login(&code, &Cancel::default());
    assert_eq!(result, Err(Error::Cancelled));
}

#[test]
fn a_vault_can_be_restored_on_another_computer() {
    let mut rng = Rng(1);
    let big = rng.bytes(3 * MIB + 5000);
    let github = GitHub::start();
    let (mut vault, recovery) =
        Vault::create(github.repo(), &computer("restore-a"), "pass").unwrap();
    let again = Vault::create(github.repo(), &computer("restore-b"), "pass");
    assert_eq!(again.err(), Some(Error::VaultExists));

    upload(
        &mut vault,
        &[("secret-name.txt", b"secret words"), ("dir/big", &big)],
    );
    assert!(contents(&vault, "dir/big") == big);

    let key = Unlock::RecoveryKey(&recovery);
    let other = Vault::open(github.repo(), &computer("restore-c"), key).unwrap();
    assert_eq!(other.index(), vault.index());
    assert_eq!(contents(&other, "secret-name.txt"), b"secret words");
    assert!(contents(&other, "dir/big") == big);
    let wrong = Unlock::Passphrase("wrong");
    let wrong = Vault::open(github.repo(), &computer("restore-d"), wrong);
    assert_eq!(wrong.err(), Some(Error::WrongKey));

    let state = github.state();
    let assets = state
        .releases
        .iter()
        .flat_map(|r| &r.assets)
        .map(|a| &a.bytes);
    for stored in assets.chain(state.files().values()) {
        for secret in [b"secret-name".as_slice(), b"secret words"] {
            assert!(!stored.windows(secret.len()).any(|w| w == secret));
        }
    }
    // The spare copy matches what is in git.
    for copy in &state.release("index").assets {
        let original = match copy.name.as_str() {
            "vault.json" => "vault.json".to_owned(),
            id => format!("index/{id}"),
        };
        assert_eq!(copy.bytes, state.files()[&original]);
    }
    assert_eq!(state.release("index").assets.len(), 2);
}

#[test]
fn broken_uploads_are_retried_without_losing_anything() {
    let data = Rng(2).bytes(4 * MIB);
    let github = GitHub::start();
    let mut vault = create(&github, "broken");
    let uploads = "POST /uploads/repos/me/vault/releases/";
    github.fail(uploads, Fault::Drop);
    github.fail(uploads, Fault::Damage);
    github.fail(uploads, Fault::Reply(502, vec![], "Bad Gateway"));
    github.fail(uploads, Fault::LoseReply);

    let options = UploadOptions {
        at_once: 2,
        now: 5,
        cancel: Cancel::default(),
    };
    let progress = Progress::default();
    let result = vault.upload(&batch(&[("f", &data)]), options, &progress);
    assert_eq!(result.stopped, None);
    assert!(github.state().faults.is_empty());
    assert!(contents(&vault, "f") == data);
    // Progress counts each asset once, however many tries it took.
    let stored: u64 = vault
        .index()
        .assets()
        .map(|(_, a)| vault_core::layout::stored_len(a.len).unwrap())
        .sum();
    assert_eq!(progress.sent(), stored);
    // The one whose reply was lost is left over, and nothing refers to it.
    assert_eq!(
        github.state().data_assets().count(),
        vault.index().assets().count() + 1
    );
}

#[test]
fn rate_limits_are_waited_out() {
    let github = GitHub::start();
    let mut vault = create(&github, "limits");
    let elapsed = |vault: &mut Vault, on: &'static str, fault: Fault| {
        let start = github.clock.now();
        github.fail(on, fault);
        let name = format!("file {start}");
        upload(vault, &[(&name, b"x")]);
        (github.clock.now() - start) / 1000
    };
    let retry = vec![("Retry-After", "120".to_owned())];
    let secondary = Fault::Reply(403, retry.clone(), "slow down");
    assert!(elapsed(&mut vault, "POST /uploads", secondary) >= 120);
    let too_many = Fault::Reply(429, retry, "slow down");
    assert!(elapsed(&mut vault, "POST /graphql", too_many) >= 120);

    let unnamed = Fault::Reply(403, vec![], "You have exceeded a secondary rate limit");
    assert!(elapsed(&mut vault, "POST /graphql", unnamed) >= 60);

    let reset = github.clock.now() / 1000 + 1800;
    let used_up = vec![
        ("X-RateLimit-Remaining", "0".to_owned()),
        ("X-RateLimit-Reset", reset.to_string()),
    ];
    let primary = Fault::Reply(403, used_up, "API rate limit exceeded");
    assert!(elapsed(&mut vault, "POST /graphql", primary) >= 1799);

    // An ordinary refusal is an error, not something to wait for.
    github.fail(
        "POST /graphql",
        Fault::Reply(403, vec![], "Resource not accessible"),
    );
    let folder = Change::Put {
        path: "folder".into(),
        entry: Entry::Folder,
    };
    let refused = vault.save(vec![folder]);
    assert!(matches!(refused, Err(Error::Http { status: 403, .. })));
}

#[test]
fn a_save_whose_reply_is_lost_happens_once() {
    let github = GitHub::start();
    let mut vault = create(&github, "lost-reply");
    github.fail("POST /graphql", Fault::LoseReply);
    upload(&mut vault, &[("a", b"1")]);
    // README, vault.json and one save.
    assert_eq!(github.state().commits.len(), 3);
    assert_eq!(paths(&vault), ["a"]);
    upload(&mut vault, &[("b", b"2")]);
    let fresh = open(&github, &computer("lost-reply-2")).unwrap();
    assert_eq!(paths(&fresh), ["a", "b"]);
}

#[test]
fn creating_a_vault_survives_a_lost_reply() {
    let github = GitHub::start();
    github.fail("POST /graphql", Fault::LoseReply);
    let vault = create(&github, "create-lost");
    assert_eq!(github.state().commits.len(), 2);
    assert!(open(&github, &computer("create-lost-2")).unwrap().header() == vault.header());
}

#[test]
fn uploads_survive_being_unable_to_save() {
    let github = GitHub::start();
    let mut vault = create(&github, "unsaved");
    let refuse = || Fault::Reply(403, vec![], "Resource not accessible");
    github.fail("POST /graphql", refuse());
    let result = upload_with(&mut vault, &[("a", b"1")], 1);
    assert!(result.stopped.is_some());
    assert!(paths(&vault).is_empty());

    vault.save_unsaved().unwrap();
    assert_eq!(contents(&vault, "a"), b"1");
    assert_eq!(github.state().data_assets().count(), 1);
}

#[test]
fn two_computers_merge_their_changes() {
    let github = GitHub::start();
    let (dir_a, dir_b) = (computer("merge-a"), computer("merge-b"));
    let mut a = Vault::create(github.repo(), &dir_a, "pass").unwrap().0;
    let mut b = open(&github, &dir_b).unwrap();
    upload(&mut a, &[("same.txt", b"from a"), ("only-a", b"a")]);
    upload(&mut b, &[("same.txt", b"from b"), ("only-b", b"b")]);
    a.refresh().unwrap();

    for vault in [&a, &b] {
        assert_eq!(
            paths(vault),
            ["only-a", "only-b", "same (2).txt", "same.txt"]
        );
        // B can find assets that A uploaded after B opened the vault.
        assert_eq!(contents(vault, "same.txt"), b"from a");
        assert_eq!(contents(vault, "same (2).txt"), b"from b");
    }
}

#[test]
fn download_links_are_reused_until_they_expire() {
    let github = GitHub::start();
    let mut vault = create(&github, "links");
    upload(&mut vault, &[("a", b"1"), ("b", b"2")]);
    let link_requests = || github.state().count("GET /repos/me/vault/releases/assets/");
    for _ in 0..3 {
        contents(&vault, "a");
        contents(&vault, "b");
    }
    assert_eq!(link_requests(), 1);
    github.state().links += 1;
    assert_eq!(contents(&vault, "a"), b"1");
    contents(&vault, "b");
    assert_eq!(link_requests(), 2);
}

#[test]
fn cancelling_keeps_what_was_finished() {
    let data = Rng(3).bytes(6 * MIB);
    let github = GitHub::start();
    let mut vault = create(&github, "cancel");
    let cancel = Cancel::default();
    let options = UploadOptions {
        at_once: 1,
        now: 5,
        cancel: cancel.clone(),
    };
    let progress = Progress::default();
    let files = batch(&[("early", b"hi"), ("late", &data)]);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            while progress.sent() < 2 * MIB as u64 {
                std::thread::yield_now();
            }
            cancel.cancel();
        });
        vault.upload(&files, options, &progress)
    });
    assert_eq!(result.stopped, Some(Error::Cancelled));
    assert_eq!(contents(&vault, "early"), b"hi");
    let Some(Entry::Partial(late)) = vault.index().get("late") else {
        panic!("{:?}", vault.index().get("late"));
    };
    let stored = late.stored();
    assert!(stored > 0);

    // Adding it again sends only the rest, even from another computer.
    let mut other = open(&github, &computer("cancel-2")).unwrap();
    let source: Box<dyn Source> = Box::new(Memory(Arc::new(data.clone())));
    let queued = Queued {
        path: "late".into(),
        source,
        have: Some(late.clone()),
    };
    let rest = Batch::resuming(vec![queued], 1);
    assert_eq!(rest.total(), data.len() as u64 - stored);
    let options = UploadOptions {
        at_once: 2,
        now: 6,
        cancel: Cancel::default(),
    };
    let result = other.upload(&rest, options, &Progress::default());
    assert_eq!(result.stopped, None);
    assert_eq!(paths(&other), ["early", "late"]);
    assert!(contents(&other, "late") == data);
}

#[test]
fn an_upload_never_replaces_a_file_someone_else_added() {
    let github = GitHub::start();
    let mut a = create(&github, "taken-a");
    let mut b = open(&github, &computer("taken-b")).unwrap();
    let files = batch(&[("same", b"from b")]);
    upload(&mut a, &[("same", b"from a")]);
    // B learns of it after planning its own upload.
    b.refresh().unwrap();
    let options = UploadOptions {
        at_once: 1,
        now: 5,
        cancel: Cancel::default(),
    };
    assert_eq!(
        b.upload(&files, options, &Progress::default()).stopped,
        None
    );
    assert_eq!(contents(&b, "same"), b"from a");
    assert_eq!(contents(&b, "same (2)"), b"from b");
}

fn on_github(github: &GitHub) -> usize {
    github.state().data_assets().count()
}

fn strings(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|p| (*p).to_owned()).collect()
}

#[test]
fn removing_frees_assets_that_nothing_else_uses() {
    let github = GitHub::start();
    let mut vault = create(&github, "remove");
    let big = Rng(4).bytes(2 * MIB + 50);
    upload(
        &mut vault,
        &[("dir/big", &big), ("small", b"s"), ("empty", b"")],
    );
    assert_eq!(on_github(&github), 3);

    vault.remove(&strings(&["dir/big"])).unwrap();
    // The last asset is shared, and the folder is kept.
    assert_eq!(on_github(&github), 1);
    assert_eq!(paths(&vault), ["dir", "empty", "small"]);
    assert_eq!(contents(&vault, "small"), b"s");

    upload(&mut vault, &[("dir/x/1", b"1"), ("dir/x/2", b"2")]);
    vault.remove(&strings(&["dir", "small"])).unwrap();
    assert_eq!(paths(&vault), ["empty"]);
    assert_eq!(on_github(&github), 0);
    let fresh = open(&github, &computer("remove-2")).unwrap();
    assert_eq!(paths(&fresh), ["empty"]);

    // Nothing is deleted from GitHub unless the index was saved first.
    upload(&mut vault, &[("kept", b"k")]);
    github.fail("POST /graphql", Fault::Reply(403, vec![], "no"));
    assert!(vault.remove(&strings(&["kept"])).is_err());
    assert_eq!(contents(&vault, "kept"), b"k");
}

#[test]
fn moving_and_renaming_change_only_the_index() {
    let github = GitHub::start();
    let mut vault = create(&github, "move");
    upload(&mut vault, &[("a/x", b"ax"), ("b/x", b"bx"), ("y", b"y")]);
    let uploads = github.state().count("POST /uploads");

    let moved = vault.move_into(&strings(&["a/x", "y"]), "b").unwrap();
    assert_eq!(moved, ["b/x (2)", "b/y"]);
    assert_eq!(paths(&vault), ["a", "b/x", "b/x (2)", "b/y"]);
    assert_eq!(contents(&vault, "b/x (2)"), b"ax");
    assert_eq!(
        vault.move_into(&strings(&["b"]), "new/deep").unwrap(),
        ["new/deep/b"]
    );
    assert_eq!(contents(&vault, "new/deep/b/y"), b"y");
    assert!(vault.move_into(&strings(&["new"]), "new/deep").is_err());

    assert_eq!(vault.rename("new/deep/b/y", "z").unwrap(), "new/deep/b/z");
    assert_eq!(vault.rename("new/deep/b/z", "x"), Err(Error::Conflict));
    for bad in ["", "..", "a/b"] {
        assert_eq!(vault.rename("a", bad), Err(Error::BadPath), "{bad}");
    }
    let data_uploads = |github: &GitHub| {
        let state = github.state();
        state.count("POST /uploads") - state.release("index").assets.len()
    };
    // Only spare copies of the index were uploaded.
    assert_eq!(on_github(&github), 1);
    assert!(data_uploads(&github) <= uploads);
}

fn compact(vault: &mut Vault, cancel: Cancel) -> TransferResult {
    let options = UploadOptions {
        at_once: 2,
        now: 9,
        cancel,
    };
    vault.compact(&options, &Progress::default())
}

#[test]
fn compacting_merges_what_is_left_and_loses_nothing() {
    let github = GitHub::start();
    let mut vault = create(&github, "compact");
    let mut rng = Rng(5);
    let files: Vec<(String, Vec<u8>)> = (0..12)
        .map(|n| (format!("f{n:02}"), rng.bytes(300_000 + n * 1000)))
        .collect();
    let all: Vec<(&str, &[u8])> = files.iter().map(|(p, d)| (p.as_str(), &d[..])).collect();
    for group in all.chunks(4) {
        upload(&mut vault, group);
    }
    let before = on_github(&github);
    let gone: Vec<String> = files.iter().step_by(3).map(|(p, _)| p.clone()).collect();
    vault.remove(&gone).unwrap();
    let check = |vault: &Vault| {
        for (path, data) in files.iter().filter(|(p, _)| !gone.contains(p)) {
            assert!(contents(vault, path) == *data, "{path}");
        }
    };

    let waste = vault.waste().unwrap();
    assert!(waste.frees > 1_000_000, "{waste:?}");
    assert_eq!(waste.into, 1);

    // Connections break both ways, and it still works.
    github.fail("/cdn/", Fault::Cut);
    github.fail("/cdn/", Fault::Drop);
    github.fail("POST /uploads", Fault::Drop);
    let mut other = open(&github, &computer("compact-2")).unwrap();
    other.rename("f01", "renamed").unwrap();
    other.rename("renamed", "f01").unwrap();
    let result = compact(&mut vault, Cancel::default());
    assert_eq!(result.stopped, None);
    assert!(result.failures.is_empty(), "{:?}", result.failures);
    assert!(github.state().faults.is_empty());
    check(&vault);
    assert!(before > 1);
    assert_eq!(on_github(&github), 1);
    assert_eq!(vault.waste(), None);
    check(&open(&github, &computer("compact-3")).unwrap());
    other.refresh().unwrap();
    check(&other);
}

#[test]
fn an_interrupted_compaction_keeps_every_file() {
    let github = GitHub::start();
    let mut vault = create(&github, "compact-stop");
    let data = Rng(6).bytes(500_000);
    upload(&mut vault, &[("keep", &data), ("drop", &data)]);
    vault.remove(&strings(&["drop"])).unwrap();
    let old = vault.index().assets().next().unwrap().0;

    let cancel = Cancel::default();
    cancel.cancel();
    assert_eq!(compact(&mut vault, cancel).stopped, Some(Error::Cancelled));
    github.fail("POST /graphql", Fault::Reply(403, vec![], "no"));
    assert!(compact(&mut vault, Cancel::default()).stopped.is_some());
    assert!(contents(&vault, "keep") == data);
    assert_eq!(on_github(&github), 2, "the copy is not in the index");

    // A damaged asset is reported and kept.
    let damage = |github: &GitHub| {
        for release in &mut github.state().releases {
            for asset in release
                .assets
                .iter_mut()
                .filter(|a| a.name == old.to_string())
            {
                asset.bytes[100] ^= 1;
            }
        }
    };
    damage(&github);
    let result = compact(&mut vault, Cancel::default());
    assert_eq!(result.stopped, None);
    assert_eq!(result.failures.len(), 1);
    assert!(vault.index().asset(old).is_some());
    damage(&github);

    // The copy left over is cleared away, but only once it is a day old.
    let left = on_github(&github);
    assert_eq!(compact(&mut vault, Cancel::default()).stopped, None);
    assert!(contents(&vault, "keep") == data);
    assert!(on_github(&github) > 1 && on_github(&github) <= left);
    github
        .clock
        .sleep(std::time::Duration::from_secs(25 * 3600));
    upload(&mut vault, &[("new", b"n")]);
    assert_eq!(compact(&mut vault, Cancel::default()).stopped, None);
    assert_eq!(on_github(&github), 1);
    assert!(contents(&vault, "keep") == data);
    assert_eq!(contents(&vault, "new"), b"n");
}

#[test]
fn an_upload_paused_for_days_is_not_recorded_if_it_was_cleared_away() {
    let github = GitHub::start();
    let mut vault = create(&github, "paused");
    github.fail("POST /graphql", Fault::Reply(403, vec![], "no"));
    assert!(upload_with(&mut vault, &[("a", b"1")], 1).stopped.is_some());

    github
        .clock
        .sleep(std::time::Duration::from_secs(48 * 3600));
    let mut other = open(&github, &computer("paused-2")).unwrap();
    upload(&mut other, &[("b", b"2")]);
    assert_eq!(compact(&mut other, Cancel::default()).stopped, None);
    assert_eq!(on_github(&github), 1);

    assert!(vault.save_unsaved().is_err());
    assert!(vault.index().get("a").is_none());
    upload(&mut vault, &[("a", b"1")]);
    assert_eq!(contents(&vault, "a"), b"1");
}

#[test]
fn the_index_is_compacted_and_its_copies_follow() {
    let github = GitHub::start();
    let mut vault = create(&github, "snapshots");
    for n in 0..70 {
        let folder = Change::Put {
            path: format!("folder {n}"),
            entry: Entry::Folder,
        };
        vault.save(vec![folder]).unwrap();
    }
    let state = github.state();
    let segments = state
        .files()
        .keys()
        .filter(|p| p.starts_with("index/"))
        .count();
    // 64 segments, replaced by a snapshot that holds the 65th change too.
    assert_eq!(segments, 6);
    assert_eq!(state.release("index").assets.len(), segments + 1);
    drop(state);
    let fresh = open(&github, &computer("snapshots-2")).unwrap();
    assert_eq!(fresh.index().entries().count(), 70);
}

#[test]
fn the_local_copy_saves_requests_and_detects_old_data() {
    let github = GitHub::start();
    let dir = computer("cache");
    let mut vault = Vault::create(github.repo(), &dir, "pass").unwrap().0;
    upload(&mut vault, &[("a", b"1")]);
    upload(&mut vault, &[("b", b"2")]);
    let blobs = || github.state().count("GET /repos/me/vault/git/blobs/");

    let before = blobs();
    open(&github, &dir).unwrap();
    // Only vault.json is fetched.
    assert_eq!(blobs() - before, 1);

    for entry in std::fs::read_dir(dir.join("me~vault")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none() {
            std::fs::write(path, b"damaged").unwrap();
        }
    }
    assert_eq!(paths(&open(&github, &dir).unwrap()), ["a", "b"]);
    let before = blobs();
    open(&github, &dir).unwrap();
    assert_eq!(blobs() - before, 1);

    // Someone puts the repository back to an earlier state.
    let older = github.state().commits.len() - 2;
    github.state().shown = Some(older);
    assert_eq!(open(&github, &dir).err(), Some(Error::RolledBack));
}

#[test]
fn a_passphrase_changed_elsewhere_is_noticed() {
    let github = GitHub::start();
    let dir = computer("changed");
    let vault = Vault::create(github.repo(), &dir, "old").unwrap().0;
    let mut header = vault.header().clone();
    header.set_passphrase(vault.master(), "new").unwrap();
    let json = header.to_json().into_bytes();
    let mut files = github.state().files().clone();
    files.insert("vault.json".into(), json);
    github.state().commits.push(files);

    let try_with = |passphrase: &str| {
        let unlock = Unlock::Passphrase(passphrase);
        let known = Known::unlock(&dir, "me/vault", unlock)?;
        Vault::open_known(github.repo(), &dir, unlock, known).map(drop)
    };
    assert_eq!(try_with("old"), Err(Error::PassphraseChanged));
    assert_eq!(try_with("old"), Err(Error::WrongKey));
    assert_eq!(try_with("new"), Ok(()));
}

#[test]
fn downloads_carry_on_after_a_lost_connection() {
    let github = GitHub::start();
    let mut vault = create(&github, "download");
    let mut rng = Rng(9);
    let big: Vec<u8> = (0..3 * MIB + 77).map(|_| rng.next() as u8).collect();
    upload(
        &mut vault,
        &[("big", &big), ("small", b"hello"), ("empty", b"")],
    );

    let to = computer("download-to");
    let wanted = |names: &[&str]| -> Vec<Wanted> {
        let wanted = names.iter().map(|name| Wanted {
            file: file(&vault, name),
            to: to.join(name),
        });
        wanted.collect()
    };
    let get = |names: &[&str], cancel: &Cancel| {
        let progress = Progress::default();
        let result = vault.download(&wanted(names), 2, cancel, &progress);
        (result, progress.sent())
    };
    github.fail("/cdn/", Fault::Cut);
    github.fail("/cdn/", Fault::Drop);
    let (result, sent) = get(&["big", "small", "empty"], &Cancel::default());
    assert_eq!(result.stopped, None);
    assert!(result.failures.is_empty());
    assert_eq!(sent, big.len() as u64 + 5);
    assert_eq!(std::fs::read(to.join("big")).unwrap(), big);
    assert_eq!(std::fs::read(to.join("small")).unwrap(), b"hello");
    assert_eq!(std::fs::read(to.join("empty")).unwrap(), b"");

    // Nothing is replaced, and a damaged file does not stop the others.
    std::fs::write(to.join("small"), "mine").unwrap();
    let damaged = file(&vault, "big").extents[1].asset.to_string();
    for release in &mut github.state().releases {
        for asset in release.assets.iter_mut().filter(|a| a.name == damaged) {
            asset.bytes[100] ^= 1;
        }
    }
    let (result, _) = get(&["big", "small"], &Cancel::default());
    assert_eq!(result.stopped, None);
    assert_eq!(result.failures.len(), 1);
    assert_eq!(std::fs::read(to.join("small")).unwrap(), b"mine");
    assert_eq!(std::fs::read(to.join("small (2)")).unwrap(), b"hello");

    let cancel = Cancel::default();
    cancel.cancel();
    assert_eq!(get(&["small"], &cancel).0.stopped, Some(Error::Cancelled));
    let left = std::fs::read_dir(&to).unwrap().count();
    assert_eq!(left, 4, "an unfinished file was left behind");
}

#[test]
fn a_full_release_is_followed_by_a_new_one() {
    let github = GitHub::start();
    drop(create(&github, "full"));
    let assets = (0..999).map(|n| Asset {
        id: 100_000 + n,
        name: format!("{n:032x}"),
        bytes: vec![],
        created: 0,
    });
    github.state().releases.push(Release {
        id: 99_999,
        tag: "vault-0001".into(),
        assets: assets.collect(),
    });
    let mut vault = open(&github, &computer("full-2")).unwrap();
    let data = Rng(4).bytes(3 * MIB);
    upload(&mut vault, &[("f", &data)]);
    let state = github.state();
    assert_eq!(state.release("vault-0001").assets.len(), 1000);
    assert_eq!(state.release("vault-0002").assets.len(), 2);
}

/// Lets the app use another repository.
fn spare(github: &GitHub, name: &str) -> RepoInfo {
    let repo = repository(name, true);
    github.state().repositories.push(repo.clone());
    serde_json::from_value(repo).unwrap()
}

/// Assets in each data release of a repository other than the vault's own.
fn held(github: &GitHub, name: &str) -> Vec<usize> {
    let state = github.state();
    let releases = state.others.get(name).map(|o| &o.releases[..]);
    let releases = releases.unwrap_or_default().iter();
    let releases = releases.filter(|r| r.tag != "index");
    releases.map(|r| r.assets.len()).collect()
}

/// More than one full 1 MiB asset, as stored, but less than two.
const ONE_ASSET: u64 = (MIB + MIB / 2) as u64;

#[test]
fn a_file_can_span_repositories_and_releases() {
    let github = GitHub::start();
    let mut vault = create(&github, "span");
    let (b, c) = (spare(&github, "me/b"), spare(&github, "me/c"));
    vault.set_limit(HOME, ONE_ASSET).unwrap();
    vault.add_repo(&b, 2 * ONE_ASSET).unwrap();
    vault.add_repo(&c, DEFAULT_LIMIT).unwrap();
    let split = Split {
        per_release: 2,
        fill: Fill::InOrder,
    };
    vault.set_split(split).unwrap();

    let data = Rng(11).bytes(9 * MIB);
    upload(&mut vault, &[("big", &data)]);
    assert_eq!(github.state().data_assets().count(), 1);
    assert_eq!(held(&github, "me/b"), [2]);
    assert_eq!(held(&github, "me/c"), [2, 2, 2]);
    assert_eq!(contents(&vault, "big"), data);

    // Another computer learns all of it from the vault.
    let other = open(&github, &computer("span-2")).unwrap();
    assert_eq!(contents(&other, "big"), data);
    assert_eq!(other.storage(), vault.storage());
    assert_eq!(other.storage().split, split);
    assert_eq!(other.storage().repos[1].name, "me/b");
}

#[test]
fn assets_can_be_spread_evenly() {
    let github = GitHub::start();
    let mut vault = create(&github, "evenly");
    vault
        .add_repo(&spare(&github, "me/b"), DEFAULT_LIMIT)
        .unwrap();
    vault
        .set_split(Split {
            fill: Fill::Evenly,
            ..Split::default()
        })
        .unwrap();
    let data = Rng(12).bytes(6 * MIB);
    upload(&mut vault, &[("f", &data)]);
    assert_eq!(github.state().data_assets().count(), 3);
    assert_eq!(held(&github, "me/b"), [3]);
    assert_eq!(contents(&vault, "f"), data);
}

#[test]
fn an_upload_stops_at_the_limits_and_carries_on_with_more_room() {
    let github = GitHub::start();
    let mut vault = create(&github, "limits");
    vault.set_limit(HOME, ONE_ASSET).unwrap();
    let data = Rng(13).bytes(3 * MIB);
    let files: &[(&str, &[u8])] = &[("f", &data)];
    assert!(!vault.storage().fits(&batch(files).stored_sizes()));
    let result = upload_with(&mut vault, files, 1);
    assert_eq!(result.stopped, Some(Error::Full));
    assert_eq!(github.state().data_assets().count(), 1);
    assert!(matches!(vault.index().get("f"), Some(Entry::Partial(_))));

    let b = spare(&github, "me/b");
    vault.add_repo(&b, DEFAULT_LIMIT).unwrap();
    assert!(vault.storage().fits(&batch(files).stored_sizes()));
    // The new room counts straight away, and deleting gives room back.
    upload(&mut vault, &[("g", &data)]);
    assert_eq!(contents(&vault, "g"), data);
    let used = vault.storage().repos[1].used;
    vault.remove(&["g".into()]).unwrap();
    assert!(used > 0 && vault.storage().repos[1].used == 0);
    assert_eq!(held(&github, "me/b"), [0]);
}

#[test]
fn a_vault_opens_without_a_repository_that_is_gone() {
    let github = GitHub::start();
    let mut vault = create(&github, "gone");
    upload(&mut vault, &[("here", b"here")]);
    vault.set_limit(HOME, 0).unwrap();
    let mut b = spare(&github, "me/b");
    vault.add_repo(&b, DEFAULT_LIMIT).unwrap();
    upload(&mut vault, &[("there", b"there"), ("too", b"too")]);

    github.state().repositories.pop();
    let mut vault = open(&github, &computer("gone-2")).unwrap();
    assert!(!vault.storage().repos[1].reachable);
    assert_eq!(contents(&vault, "here"), b"here");
    let to = computer("gone-files");
    let wanted = ["here", "there", "too"].map(|name| Wanted {
        file: file(&vault, name),
        to: to.join(name),
    });
    let result = vault.download(&wanted, 2, &Cancel::default(), &Progress::default());
    assert_eq!(result.stopped, None);
    assert_eq!(result.failures.len(), 2);
    assert!(result.failures[0].reason.contains("no access to me/b"));
    let result = upload_with(&mut vault, &[("new", b"new")], 1);
    assert_eq!(result.stopped, Some(Error::Full));

    // It comes back under a new name.
    b.full_name = "me/renamed".into();
    let mut state = github.state();
    let contents_of_b = state.others.remove("me/b").unwrap();
    state.others.insert(b.full_name.clone(), contents_of_b);
    state.repositories.push(serde_json::to_value(&b).unwrap());
    drop(state);
    vault.refresh().unwrap();
    assert_eq!(contents(&vault, "there"), b"there");
    assert_eq!(vault.storage().repos[1].name, "me/renamed");
}

#[test]
fn a_repository_never_serves_two_vaults() {
    let github = GitHub::start();
    let mut vault = create(&github, "two");
    let b = spare(&github, "me/b");
    vault.add_repo(&b, DEFAULT_LIMIT).unwrap();
    let marker =
        github.state().others["me/b"].commits.last().unwrap()["ghvault-storage.json"].clone();

    // Another vault uses this one, or something unknown is stored in it.
    for (name, file) in [("me/c", "ghvault-storage.json"), ("me/d", "vault.json")] {
        let info = spare(&github, name);
        let files = [(file.to_owned(), br#"{"id":"another"}"#.to_vec())];
        let mut state = github.state();
        let other = state.others.entry(name.into()).or_default();
        other.commits.push(files.into());
        drop(state);
        let refused = vault.add_repo(&info, DEFAULT_LIMIT).unwrap_err();
        assert!(matches!(refused, Error::StorageRepo | Error::VaultExists));
    }
    let e = spare(&github, "me/e");
    let mut state = github.state();
    state.others.entry("me/e".into()).or_default().releases = vec![Release {
        id: 77_777,
        tag: "vault-0001".into(),
        assets: vec![],
    }];
    drop(state);
    let refused = vault.add_repo(&e, DEFAULT_LIMIT);
    assert_eq!(refused, Err(Error::StorageRepo));
    assert_eq!(vault.storage().repos.len(), 2);

    // Nor can a new vault be made where one already gives room.
    let repo = vault_core::github::repo::Repo::new(github.repo_client(), &b);
    let part = |name: &str| Found::Part {
        main: name.into(),
        id: 0,
    };
    assert_eq!(Vault::find(&repo), Ok(part("me/vault")));
    let made = Vault::create(repo, &computer("two-b"), "pass");
    assert_eq!(made.err(), Some(Error::StorageRepo));
    let state = github.state();
    let now = &state.others["me/b"].commits.last().unwrap()["ghvault-storage.json"];
    assert_eq!(*now, marker);
}

#[test]
fn two_computers_can_add_repositories_at_once() {
    let github = GitHub::start();
    let mut one = create(&github, "both-1");
    let mut two = open(&github, &computer("both-2")).unwrap();
    let (b, c) = (spare(&github, "me/b"), spare(&github, "me/c"));
    one.add_repo(&b, 5).unwrap();
    two.add_repo(&c, 6).unwrap();
    two.add_repo(&b, 7).unwrap();
    one.refresh().unwrap();
    let limits = |vault: &Vault| {
        let repos = vault.storage().repos.into_iter().skip(1);
        let mut limits: Vec<_> = repos.map(|r| (r.name, r.limit, r.reachable)).collect();
        limits.sort();
        limits
    };
    let expected = [("me/b".to_owned(), 5, true), ("me/c".to_owned(), 6, true)];
    assert_eq!(limits(&one), expected);
    assert_eq!(limits(&two), expected);
}

#[test]
fn compacting_works_across_full_repositories() {
    let github = GitHub::start();
    let mut vault = create(&github, "compact-many");
    let half = Rng(14).bytes(MIB / 2);
    vault.set_limit(HOME, ONE_ASSET).unwrap();
    let b = spare(&github, "me/b");
    vault.add_repo(&b, ONE_ASSET).unwrap();
    let files: Vec<(&str, &[u8])> = ["a", "b", "c", "d"].map(|n| (n, &half[..])).to_vec();
    upload(&mut vault, &files);
    vault.remove(&["b".into(), "d".into()]).unwrap();
    vault.set_limit(HOME, 0).unwrap();
    vault.set_limit(b.id, 0).unwrap();

    let before: u64 = vault.storage().repos.iter().map(|r| r.used).sum();
    let options = UploadOptions {
        at_once: 1,
        now: 6,
        cancel: Cancel::default(),
    };
    let result = vault.compact(&options, &Progress::default());
    assert_eq!(result.stopped, None);
    let after: u64 = vault.storage().repos.iter().map(|r| r.used).sum();
    assert!(after < before, "{after} of {before}");
    for name in ["a", "c"] {
        assert_eq!(contents(&vault, name), half);
    }
    // What GitHub holds agrees with what we counted.
    let other = open(&github, &computer("compact-many-2")).unwrap();
    assert_eq!(other.storage(), vault.storage());
}

fn options() -> UploadOptions {
    UploadOptions {
        at_once: 2,
        now: 7,
        cancel: Cancel::default(),
    }
}

/// Names of the spare index copies in a repository.
fn copies(github: &GitHub, name: &str) -> Vec<String> {
    let state = github.state();
    let releases = match name {
        "me/vault" => &state.releases,
        _ => &state.others[name].releases,
    };
    let index = releases.iter().find(|r| r.tag == "index").unwrap();
    let mut names: Vec<_> = index.assets.iter().map(|a| a.name.clone()).collect();
    names.sort();
    names
}

#[test]
fn removing_a_repository_moves_its_files_out_first() {
    let github = GitHub::start();
    let mut vault = create(&github, "remove");
    let b = spare(&github, "me/b");
    vault.set_limit(HOME, ONE_ASSET).unwrap();
    vault.add_repo(&b, DEFAULT_LIMIT).unwrap();
    let data = Rng(21).bytes(4 * MIB);
    upload(&mut vault, &[("f", &data), ("g", b"gone")]);
    vault.remove(&["g".into()]).unwrap();

    // Without room elsewhere it stays, and so does everything in it.
    let result = vault.remove_repo(b.id, &options(), &Progress::default());
    assert_eq!(result.stopped, Some(Error::Full));
    assert_eq!(vault.storage().repos.len(), 2);
    assert_eq!(contents(&vault, "f"), data);

    vault.set_limit(HOME, DEFAULT_LIMIT).unwrap();
    let result = vault.remove_repo(b.id, &options(), &Progress::default());
    assert_eq!(result.stopped, None);
    assert!(result.failures.is_empty());
    assert_eq!(vault.storage().repos.len(), 1);
    assert_eq!(contents(&vault, "f"), data);
    let state = github.state();
    assert!(state.others["me/b"].releases.is_empty());
    let left = state.others["me/b"].commits.last().unwrap();
    assert_eq!(left.keys().collect::<Vec<_>>(), ["README.md"]);
    drop(state);

    github.state().repositories.pop();
    let mut other = open(&github, &computer("remove-2")).unwrap();
    assert_eq!(contents(&other, "f"), data);
    assert_eq!(other.storage(), vault.storage());
    // The vault's own repository can't go.
    let result = other.remove_repo(HOME, &options(), &Progress::default());
    assert_eq!(result.stopped, Some(Error::Conflict));

    // It can be added again.
    github.state().repositories.push(repository("me/b", true));
    other.add_repo(&b, DEFAULT_LIMIT).unwrap();
    other.set_limit(HOME, 0).unwrap();
    upload(&mut other, &[("again", b"again")]);
    assert_eq!(contents(&other, "again"), b"again");
}

#[test]
fn a_repository_that_cannot_be_reached_is_removed_only_if_nothing_is_lost() {
    let github = GitHub::start();
    let mut vault = create(&github, "remove-away");
    let b = spare(&github, "me/b");
    vault.add_repo(&b, DEFAULT_LIMIT).unwrap();
    vault.set_limit(HOME, 0).unwrap();
    upload(&mut vault, &[("f", b"f")]);
    vault.set_limit(HOME, DEFAULT_LIMIT).unwrap();
    github.state().repositories.pop();
    let result = vault.remove_repo(b.id, &options(), &Progress::default());
    assert!(matches!(result.stopped, Some(Error::Io(_))));
    assert_eq!(vault.storage().repos.len(), 2);
    vault.remove(&["f".into()]).unwrap();
    let result = vault.remove_repo(b.id, &options(), &Progress::default());
    assert_eq!(result.stopped, None);
    assert_eq!(vault.storage().repos.len(), 1);
}

#[test]
fn an_upload_survives_its_repository_being_removed() {
    let github = GitHub::start();
    let mut one = create(&github, "race-1");
    let b = spare(&github, "me/b");
    one.add_repo(&b, DEFAULT_LIMIT).unwrap();
    one.set_limit(HOME, 0).unwrap();
    let mut two = open(&github, &computer("race-2")).unwrap();
    one.set_limit(HOME, DEFAULT_LIMIT).unwrap();
    let result = one.remove_repo(b.id, &options(), &Progress::default());
    assert_eq!(result.stopped, None);

    // This one has not heard, and still stores in it.
    let result = upload_with(&mut two, &[("f", b"late")], 1);
    assert_eq!(result.stopped, None);
    let mut three = open(&github, &computer("race-3")).unwrap();
    assert_eq!(contents(&three, "f"), b"late");
    assert_eq!(three.storage().repos.len(), 2, "it was put back");

    // Now the release that it stores in is deleted too.
    three.set_limit(HOME, 0).unwrap();
    two.refresh().unwrap();
    three.set_limit(HOME, DEFAULT_LIMIT).unwrap();
    let result = three.remove_repo(b.id, &options(), &Progress::default());
    assert_eq!(result.stopped, None);
    let result = upload_with(&mut two, &[("g", b"later")], 1);
    assert!(matches!(
        result.stopped,
        Some(Error::Http { status: 404, .. })
    ));
    upload(&mut two, &[("g", b"later")]);
    three.refresh().unwrap();
    assert_eq!(contents(&three, "f"), b"late");
    assert_eq!(contents(&three, "g"), b"later");
}

#[test]
fn every_repository_has_the_index_and_can_restore_the_vault() {
    let github = GitHub::start();
    let mut vault = create(&github, "restore");
    let (b, c) = (spare(&github, "me/b"), spare(&github, "me/c"));
    vault.add_repo(&b, 5 * ONE_ASSET).unwrap();
    vault.add_repo(&c, DEFAULT_LIMIT).unwrap();
    upload(&mut vault, &[("lost", b"lost")]);
    vault.set_limit(HOME, 0).unwrap();
    // Enough saves to replace the segments with a snapshot on the way.
    for n in 0..70 {
        vault.set_limit(HOME, n % 2).unwrap();
    }
    let data = Rng(22).bytes(3 * MIB);
    upload(&mut vault, &[("kept", &data)]);
    let own = copies(&github, "me/vault");
    assert!(own.contains(&"vault.json".to_owned()) && own.len() > 1);
    assert_eq!(copies(&github, "me/b"), own);
    assert_eq!(copies(&github, "me/c"), own);

    // The main repository is deleted.
    let gone = std::mem::take(&mut github.state().releases);
    drop(gone);
    let client = github.repo_client();
    let repo = |info: &RepoInfo| vault_core::github::repo::Repo::new(client.clone(), info);
    let dir = computer("restore-2");
    let wrong = Vault::restore(repo(&b), &dir, Unlock::Passphrase("wrong"));
    assert_eq!(wrong.err(), Some(Error::WrongKey));
    assert!(matches!(Vault::find(&repo(&b)), Ok(Found::Part { .. })));

    let mut restored = Vault::restore(repo(&b), &dir, Unlock::Passphrase("pass")).unwrap();
    assert_eq!(contents(&restored, "kept"), data);
    assert_eq!(paths(&restored), ["kept", "lost"]);
    let names: Vec<_> = restored
        .storage()
        .repos
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(names, ["me/b", "me/c"]);
    assert_eq!(restored.storage().repos[0].limit, 5 * ONE_ASSET);
    assert_eq!(Vault::find(&repo(&b)), Ok(Found::Vault));
    let main = Found::Part {
        main: "me/b".into(),
        id: b.id,
    };
    assert_eq!(Vault::find(&repo(&c)), Ok(main));

    // From here on it is a vault like any other.
    upload(&mut restored, &[("new", b"new")]);
    let again = Vault::open(repo(&b), &computer("restore-3"), Unlock::Passphrase("pass")).unwrap();
    assert_eq!(contents(&again, "kept"), data);
    assert_eq!(contents(&again, "new"), b"new");
    assert_eq!(again.storage(), restored.storage());
}
