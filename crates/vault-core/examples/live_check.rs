//! Tries a new vault against the real GitHub, with about 6 MB of random data.
//!
//! `cargo run -p vault-core --example live_check -- owner/empty-test-repo`
//!
//! The login is kept in memory only and forgotten when this ends.

use std::{sync::Arc, time::Instant};

use vault_core::{
    Error, Result,
    batch::{Batch, ReadSeek, Source, Stamp},
    github::{
        auth::{TokenStore, Tokens},
        client::Client,
        pace::Cancel,
        repo::Repo,
    },
    index::Entry,
    read,
    vault::{Progress, Unlock, UploadOptions, Vault},
};

struct Forget;

impl TokenStore for Forget {
    fn save(&self, _: &Tokens) -> Result<()> {
        Ok(())
    }
    fn forget(&self) -> Result<()> {
        Ok(())
    }
}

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

fn random(len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    getrandom::fill(&mut bytes).expect("random bytes");
    bytes
}

fn upload(vault: &mut Vault, files: &[(&str, &[u8])]) -> Result<()> {
    let files = files.iter().map(|(path, data)| {
        let source: Box<dyn Source> = Box::new(Memory(Arc::new(data.to_vec())));
        ((*path).to_owned(), source)
    });
    let options = UploadOptions {
        at_once: 2,
        now: 0,
        cancel: Cancel::default(),
    };
    let batch = Batch::new(files.collect(), 2);
    let result = vault.upload(&batch, options, &Progress::default());
    assert!(result.failures.is_empty());
    result.stopped.map_or(Ok(()), Err)
}

fn check(vault: &Vault, path: &str, expected: &[u8]) -> Result<()> {
    let Some(Entry::File(file)) = vault.index().get(path) else {
        panic!("{path} is missing");
    };
    let (store, key, index) = (vault.store(), vault.master(), vault.index());
    let mut whole = Vec::new();
    read::read_file(store, key, index, file, &mut whole)?;
    assert!(whole == expected, "{path} came back different");
    let (start, end) = (file.size / 3, file.size / 2);
    let mut part = Vec::new();
    read::read_range(store, key, index, file, start..end, &mut part)?;
    assert!(part == expected[start as usize..end as usize]);
    Ok(())
}

fn main() -> Result<()> {
    let wanted = std::env::args()
        .nth(1)
        .expect("usage: live_check owner/repo");
    let client = Client::new(Box::new(Forget), None);
    let code = client.auth().start_login()?;
    println!(
        "Open {} and enter {}",
        code.verification_uri, code.user_code
    );
    client.auth().finish_login(&code, &Cancel::default())?;
    println!("Signed in");

    let repos = client.repositories()?;
    println!("The app can reach {} repositories", repos.len());
    let info = repos
        .iter()
        .find(|r| r.full_name == wanted)
        .ok_or(Error::NoVault)?;
    assert!(info.private, "use a private repository");
    let repo = Repo::new(client.clone(), info);

    let cache = std::env::temp_dir().join(format!("ghvault-live-{}", std::process::id()));
    let mut clock = Instant::now();
    let mut done = |what: &str| {
        println!("{:6.1}s  {what}", clock.elapsed().as_secs_f32());
        clock = Instant::now();
    };
    let passphrase: String = random(16).iter().map(|b| format!("{b:02x}")).collect();
    let (mut a, recovery) = Vault::create(repo.clone(), &cache.join("a"), &passphrase)?;
    done("created the vault");

    let (big, small) = (random(5 << 20), random(1000));
    upload(
        &mut a,
        &[("photos/big.raw", &big), ("notes/small.txt", &small)],
    )?;
    done("uploaded two files in three assets");
    check(&a, "photos/big.raw", &big)?;
    check(&a, "notes/small.txt", &small)?;
    done("read them back, whole and in part");

    let key = Unlock::RecoveryKey(&recovery);
    let mut b = Vault::open(repo.clone(), &cache.join("b"), key)?;
    check(&b, "photos/big.raw", &big)?;
    done("restored on a second computer with the recovery key");

    upload(&mut a, &[("same.txt", b"from a")])?;
    upload(&mut b, &[("same.txt", b"from b")])?;
    check(&b, "same.txt", b"from a")?;
    check(&b, "same (2).txt", b"from b")?;
    done("merged two computers saving at once");

    let c = Vault::open(repo, &cache.join("c"), Unlock::Passphrase(&passphrase))?;
    assert_eq!(c.index(), b.index());
    done("opened again with the passphrase");
    std::fs::remove_dir_all(cache)?;
    println!("Everything worked");
    Ok(())
}
