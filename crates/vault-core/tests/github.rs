//! Whole vaults against a stand-in for GitHub that loses connections, limits
//! requests and lets other computers get in first.

mod common;
#[path = "common/github.rs"]
mod github;

use std::{path::PathBuf, sync::Arc};

use common::Rng;
use github::{Asset, Fault, GitHub, Keychain, Release};
use vault_core::{
    Error,
    batch::{Batch, ReadSeek, Source, Stamp},
    download::Wanted,
    github::pace::{Cancel, Clock},
    index::{Change, Entry, File},
    layout::BLOCK_DATA,
    read,
    vault::{Known, Progress, TransferResult, Unlock, UploadOptions, Vault},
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
    assert_eq!(vault.index().get("late"), None);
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
