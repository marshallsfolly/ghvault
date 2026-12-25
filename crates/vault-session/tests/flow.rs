//! Setting up and unlocking, against the stand-in for GitHub.

#[path = "../../vault-core/tests/common/github.rs"]
#[allow(dead_code)]
mod github;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use github::{Fault, GitHub, repository};
use vault_core::{
    batch::{Batch, DiskFile, Source},
    github::{
        INSTALL_URL,
        pace::{Cancel, Clock},
    },
    index::{Entry, Index},
    login::LoginFile,
    storage::{DEFAULT_LIMIT, Fill, HOME, MAX_LIMIT, Split, Storage},
};
use vault_session::{
    flow::{Command, Flow, Screen, Secret, View},
    local::{Plan, plan},
    storage::{Folders, save_recovery_key},
    transfer::{Job, Report},
};

const PASSPHRASE: &str = "orbit velvet canyon mango thirteen";

/// One computer: what the app keeps there, and the app itself.
struct Computer {
    folders: Folders,
    flow: Flow,
}

impl Computer {
    fn new(github: &GitHub, name: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join("flow")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let folders = Folders {
            settings: dir.join("settings"),
            index: dir.join("index"),
            login: dir.join("login"),
            lock: dir.join("lock"),
        };
        Self {
            flow: start(github, &folders),
            folders,
        }
    }

    fn restart(&mut self, github: &GitHub) {
        self.flow = start(github, &self.folders);
    }

    /// Everything shown while carrying out a command.
    fn all(&mut self, command: Command) -> Vec<View> {
        let mut views = Vec::new();
        self.flow.handle(command, &mut |view| views.push(view));
        views
    }

    /// Where a command led, which must be without a problem.
    fn go(&mut self, command: Command) -> Screen {
        let view = self.all(command).pop().unwrap();
        assert_eq!(view.problem, None);
        view.screen
    }

    /// Where a command led, and the problem it reported.
    fn fails(&mut self, command: Command) -> (Screen, String) {
        let view = self.all(command).pop().unwrap();
        (view.screen, view.problem.expect("a problem"))
    }

    fn connect(&mut self) -> Screen {
        self.go(Command::Connect(Cancel::default()))
    }
}

fn start(github: &GitHub, folders: &Folders) -> Flow {
    let login = LoginFile::new(folders.login.clone());
    let client = github.client_with(Box::new(login.clone()), None);
    Flow::new(client, folders.clone(), login)
}

fn secret(text: &str) -> Secret {
    text.to_owned().into()
}

fn choose() -> Command {
    Command::ChooseRepo("me/vault".into())
}

fn unlock() -> Screen {
    Screen::Unlock {
        repo: "me/vault".into(),
        lost: None,
    }
}

/// Sets up a vault and returns its recovery key.
fn set_up(computer: &mut Computer) -> Secret {
    computer.connect();
    computer.go(choose());
    let screen = computer.go(Command::CreateVault(secret(PASSPHRASE)));
    let Screen::RecoveryKey { key, .. } = screen else {
        panic!("{screen:?}");
    };
    computer.go(Command::RecoveryKeySaved);
    key
}

#[test]
fn a_new_user_gets_from_start_to_an_open_vault() {
    let github = GitHub::start();
    let mut computer = Computer::new(&github, "new-user");
    assert_eq!(computer.go(Command::Start), Screen::Connect);

    let views = computer.all(Command::Connect(Cancel::default()));
    assert!(
        views
            .iter()
            .any(|v| matches!(&v.screen, Screen::Code { code, .. } if code == "ABCD-1234"))
    );
    let Screen::Repos { repos, .. } = &views.last().unwrap().screen else {
        panic!("{views:?}");
    };
    assert_eq!(repos[0].name, "me/vault");

    let screen = computer.go(choose());
    assert!(matches!(screen, Screen::NewPassphrase { .. }));
    let (screen, problem) = computer.fails(Command::CreateVault(secret("password1")));
    assert!(matches!(screen, Screen::NewPassphrase { .. }));
    assert!(problem.contains("stronger"));
    assert!(github.state().commits.is_empty());

    let screen = computer.go(Command::CreateVault(secret(PASSPHRASE)));
    assert!(matches!(screen, Screen::RecoveryKey { .. }));
    let screen = computer.go(Command::RecoveryKeySaved);
    assert!(matches!(screen, Screen::Open { index, .. } if index.entries().count() == 0));

    assert_eq!(computer.go(Command::Lock), unlock());
    computer.restart(&github);
    let before = github.state().log.len();
    assert_eq!(computer.go(Command::Start), unlock());
    assert_eq!(
        github.state().log.len(),
        before,
        "starting used the network"
    );
    let (screen, problem) = computer.fails(Command::Unlock(secret("wrong")));
    assert_eq!(screen, unlock());
    assert!(problem.contains("not the right key"));
    assert_eq!(
        github.state().log.len(),
        before,
        "a wrong passphrase used the network"
    );
    let screen = computer.go(Command::Unlock(secret(PASSPHRASE)));
    assert!(matches!(screen, Screen::Open { .. }));
}

#[test]
fn an_existing_vault_opens_with_its_recovery_key() {
    let github = GitHub::start();
    let key = set_up(&mut Computer::new(&github, "existing-a"));

    let mut other = Computer::new(&github, "existing-b");
    other.connect();
    assert_eq!(other.go(choose()), unlock());
    let (screen, problem) = other.fails(Command::UnlockWithRecoveryKey(secret(&key[2..])));
    assert_eq!(screen, unlock());
    assert!(problem.contains("typing mistake"));
    let screen = other.go(Command::UnlockWithRecoveryKey(key));
    assert!(matches!(screen, Screen::Open { .. }));
}

#[test]
fn public_repositories_cannot_be_chosen() {
    let github = GitHub::start();
    github.state().repositories = vec![repository("me/public", false)];
    let mut computer = Computer::new(&github, "public");
    let Screen::Repos { repos, .. } = computer.connect() else {
        panic!("expected repositories");
    };
    assert!(!repos[0].private);
    let (screen, _) = computer.fails(Command::ChooseRepo("me/public".into()));
    assert!(matches!(screen, Screen::Repos { .. }));
}

#[test]
fn problems_lead_back_to_somewhere_useful() {
    let github = GitHub::start();
    let mut computer = Computer::new(&github, "problems");
    github.state().pending = vec!["access_denied"];
    assert_eq!(computer.connect(), Screen::Connect);
    let cancel = Cancel::default();
    cancel.cancel();
    assert_eq!(computer.go(Command::Connect(cancel)), Screen::Connect);

    set_up(&mut computer);
    computer.go(Command::Lock);
    for _ in 0..5 {
        github.fail("GET /repos/me/vault/git/ref", Fault::Drop);
    }
    let (screen, problem) = computer.fails(Command::Unlock(secret(PASSPHRASE)));
    assert_eq!(screen, unlock());
    assert!(problem.contains("cannot be reached"));

    // The login was revoked on GitHub. Connecting again returns to the vault.
    github.state().access += 5;
    let (screen, problem) = computer.fails(Command::Unlock(secret(PASSPHRASE)));
    assert_eq!(screen, Screen::Connect);
    assert!(problem.contains("connect again"));
    assert_eq!(computer.connect(), unlock());
    computer.go(Command::Unlock(secret(PASSPHRASE)));
}

#[test]
fn signing_out_forgets_the_login_and_the_repository() {
    let github = GitHub::start();
    let mut computer = Computer::new(&github, "sign-out");
    set_up(&mut computer);
    assert!(computer.folders.login.exists());
    assert_eq!(computer.go(Command::SignOut), Screen::Connect);
    assert!(!computer.folders.login.exists());
    computer.restart(&github);
    assert_eq!(computer.go(Command::Start), Screen::Connect);
    assert!(matches!(computer.connect(), Screen::Repos { .. }));
}

#[test]
fn the_login_is_kept_encrypted_and_survives_renewal() {
    let github = GitHub::start();
    let mut computer = Computer::new(&github, "login-file");
    computer.connect();
    assert!(
        !computer.folders.login.exists(),
        "saved before there was a key"
    );
    computer.go(choose());
    computer.go(Command::CreateVault(secret(PASSPHRASE)));
    let file = std::fs::read(&computer.folders.login).unwrap();
    assert!(!file.windows(6).any(|w| w == b"access"));

    // It expires while the app is closed, so it is renewed on the way in.
    for _ in 0..2 {
        computer.restart(&github);
        let nine_hours = std::time::Duration::from_secs(9 * 3600);
        vault_core::github::pace::Clock::sleep(&*github.clock, nine_hours);
        computer.go(Command::Unlock(secret(PASSPHRASE)));
    }
    assert_eq!(github.state().access, 3);

    // Without the file, connecting again leads straight back to the vault.
    std::fs::remove_file(&computer.folders.login).unwrap();
    computer.restart(&github);
    let (screen, _) = computer.fails(Command::Unlock(secret(PASSPHRASE)));
    assert_eq!(screen, Screen::Connect);
    assert_eq!(computer.connect(), unlock());
    computer.go(Command::Unlock(secret(PASSPHRASE)));
    assert!(computer.folders.login.exists());
}

#[test]
fn saved_recovery_keys_never_replace_each_other() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("recovery-files");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let first = save_recovery_key(&dir, "me/vault", "KEY-1").unwrap();
    let second = save_recovery_key(&dir, "me/vault", "KEY-2").unwrap();
    assert_ne!(first, second);
    assert!(std::fs::read_to_string(&first).unwrap().contains("KEY-1"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(first.metadata().unwrap().permissions().mode() & 0o077, 0);
    }
}

/// An empty folder with the user's own files.
fn user_folder(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("user")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, contents: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

/// Everything below a folder: contents for files, `None` for folders.
fn tree(folder: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut open = vec![folder.to_owned()];
    while let Some(next) = open.pop() {
        for entry in std::fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            let contents = match path.is_dir() {
                true => {
                    open.push(path.clone());
                    None
                }
                false => Some(std::fs::read(&path).unwrap()),
            };
            found.insert(path.strip_prefix(folder).unwrap().to_owned(), contents);
        }
    }
    found
}

fn opened(screen: Screen) -> (Arc<Index>, Storage, Option<Report>) {
    match screen {
        Screen::Open {
            index,
            storage,
            report,
            ..
        } => (index, storage, report),
        other => panic!("{other:?}"),
    }
}

fn scan(picks: &[PathBuf], into: &str, index: &Index) -> Plan {
    plan(picks, into, index, &Cancel::default()).unwrap()
}

impl Computer {
    fn unlock(&mut self) -> Arc<Index> {
        opened(self.go(Command::Unlock(secret(PASSPHRASE)))).0
    }

    fn upload(&mut self, plan: Plan) -> (Arc<Index>, Report) {
        let job = Arc::new(Job::upload(&plan.name, &plan.batch));
        let (index, _, report) = opened(self.go(Command::Upload(plan, job.clone())));
        let report = report.expect("a report");
        if report.title.ends_with("is stored") {
            assert_eq!(job.done(), 1.0);
            assert!(job.arriving().unwrap().iter().all(|a| *a == 1.0));
        }
        (index, report)
    }

    fn download(&mut self, path: &str, to: &Path, size: u64) -> Report {
        let job = Arc::new(Job::download(path, size));
        let command = Command::Download {
            paths: vec![path.into()],
            to: to.to_owned(),
            job: job.clone(),
        };
        let report = opened(self.go(command)).2.expect("a report");
        assert_eq!(job.left(), 0);
        report
    }
}

#[test]
fn a_folder_goes_in_and_comes_back_the_same() {
    let github = GitHub::start();
    let mut computer = Computer::new(&github, "round-trip");
    set_up(&mut computer);

    let mine = user_folder("round-trip");
    let trip = mine.join("Trip");
    write(&trip.join("day 1/a.jpg"), &[7; 3000]);
    write(&trip.join("day 1/b.txt"), b"hello");
    write(&trip.join("empty.txt"), b"");
    std::fs::create_dir_all(trip.join("nothing here")).unwrap();
    let original = tree(&trip);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&trip, trip.join("loop")).unwrap();

    let first = scan(std::slice::from_ref(&trip), "", &Index::default());
    assert_eq!(
        (first.batch.file_count(), first.batch.asset_count()),
        (3, 1)
    );
    let (index, report) = computer.upload(first);
    assert_eq!(report.title, "Trip is stored");
    #[cfg(unix)]
    assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
    assert!(index.get("Trip/day 1/b.txt").is_some());

    // Back out on another computer, twice, into the same place.
    let mut other = Computer::new(&github, "round-trip-other");
    other.connect();
    other.go(choose());
    let index = {
        let unlocked = other.unlock();
        assert_eq!(unlocked, index);
        unlocked
    };
    let to = user_folder("round-trip-to");
    for name in ["Trip", "Trip (2)"] {
        let report = other.download("Trip", &to, 3005);
        assert_eq!(report.title, "Trip is saved");
        assert!(report.note.contains(name));
        assert_eq!(tree(&to.join(name)), original);
    }
    other.download("Trip/day 1/b.txt", &to, 5);
    assert_eq!(std::fs::read(to.join("b.txt")).unwrap(), b"hello");

    // Downloaded files count as the same ones, so nothing is stored twice.
    let again = scan(&[to.join("Trip")], "", &index);
    assert!(again.is_empty());
    assert_eq!(again.already, 3);

    // A different file with the same name is kept beside the old one.
    write(&trip.join("day 1/b.txt"), b"changed");
    let changed = scan(std::slice::from_ref(&trip), "", &index);
    assert_eq!((changed.batch.file_count(), changed.already), (1, 2));
    let (index, _) = other.upload(changed);
    assert!(index.get("Trip/day 1/b.txt").is_some());
    assert!(index.get("Trip/day 1/b (2).txt").is_some());
    assert!(scan(&[trip], "", &index).is_empty(), "numbered again");
}

#[test]
fn a_cancelled_or_broken_transfer_leaves_the_vault_open() {
    let github = GitHub::start();
    let mut computer = Computer::new(&github, "cancelled");
    set_up(&mut computer);
    let mine = user_folder("cancelled");
    write(&mine.join("a.txt"), b"hello");
    let picks = [mine.join("a.txt")];

    let plan = scan(&picks, "Notes", &Index::default());
    let job = Arc::new(Job::upload(&plan.name, &plan.batch));
    job.cancel.cancel();
    let (index, _, report) = opened(computer.go(Command::Upload(plan, job)));
    assert_eq!(report.unwrap().title, "Cancelled");
    assert_eq!(index.entries().count(), 0);

    github.fail("/uploads/", Fault::Reply(400, vec![], "no"));
    let (_, report) = computer.upload(scan(&picks, "Notes", &index));
    assert_eq!(report.title, "Stopped early");
    let (index, report) = computer.upload(scan(&picks, "Notes", &index));
    assert_eq!(report.title, "a.txt is stored");
    assert!(index.get("Notes/a.txt").is_some());

    let job = Arc::new(Job::download("a.txt", 5));
    job.cancel.cancel();
    let to = user_folder("cancelled-to");
    let (_, _, report) = opened(computer.go(Command::Download {
        paths: vec!["Notes/a.txt".into()],
        to: to.clone(),
        job,
    }));
    assert_eq!(report.unwrap().title, "Cancelled");
    assert!(tree(&to).is_empty());
}

#[test]
fn files_can_be_renamed_moved_and_removed() {
    let github = GitHub::start();
    let mut computer = Computer::new(&github, "tidy");
    set_up(&mut computer);
    let mine = user_folder("tidy");
    for name in ["a.txt", "b.txt", "c.txt"] {
        write(&mine.join(name), &[name.as_bytes()[0]; 40_000]);
        computer.upload(scan(&[mine.join(name)], "", &Index::default()));
    }
    let revealed = |screen: Screen| match screen {
        Screen::Open { reveal, waste, .. } => (reveal, waste),
        other => panic!("{other:?}"),
    };
    let rename = |to: &str| Command::Rename {
        path: "a.txt".into(),
        name: to.into(),
    };
    let (screen, problem) = computer.fails(rename("b.txt"));
    assert!(matches!(screen, Screen::Open { .. }));
    assert!(problem.contains("already taken"));
    assert!(computer.fails(rename("x/y")).1.contains("can't be used"));
    let (reveal, waste) = revealed(computer.go(rename("z.txt")));
    assert_eq!(reveal, ["z.txt"]);
    // Three small assets could be one.
    let waste = waste.unwrap();
    assert_eq!((waste.assets, waste.into), (3, 1));

    let (reveal, _) = revealed(computer.go(Command::MoveInto {
        paths: vec!["z.txt".into(), "b.txt".into()],
        folder: "Old/2026".into(),
    }));
    assert_eq!(reveal, ["Old/2026/z.txt", "Old/2026/b.txt"]);

    let job = Arc::new(Job::compact(waste.moves));
    let (index, _, report) = opened(computer.go(Command::Compact(job)));
    let report = report.unwrap();
    assert_eq!(report.title, "Vault compacted");
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(index.assets().count(), 1);
    let to = user_folder("tidy-to");
    computer.download("Old/2026/z.txt", &to, 40_000);
    assert_eq!(std::fs::read(to.join("z.txt")).unwrap(), [b'a'; 40_000]);

    let (index, ..) = opened(computer.go(Command::Remove(vec!["Old".into(), "c.txt".into()])));
    assert_eq!(index.entries().count(), 0);
    assert_eq!(github.state().data_assets().count(), 0);
}

#[test]
fn adding_an_unfinished_file_again_carries_on() {
    let github = GitHub::start();
    let mut computer = Computer::new(&github, "unfinished");
    set_up(&mut computer);
    let mine = user_folder("unfinished");
    let path = mine.join("big.bin");
    let data: Vec<u8> = (0..2_500_000u32).map(|n| ((n * 7) >> 3) as u8).collect();
    write(&path, &data);

    // Assets here are 1 MiB, so that the file needs several.
    let source: Box<dyn Source> = Box::new(DiskFile(path.clone()));
    let batch = Arc::new(Batch::new(vec![("big.bin".into(), source)], 1));
    for _ in 0..2 {
        github.fail("/uploads/", Fault::Reply(400, vec![], "no"));
    }
    let mut plan = scan(std::slice::from_ref(&path), "", &Index::default());
    plan.batch = batch;
    let (index, report) = computer.upload(plan);
    assert_eq!(report.title, "Stopped early");
    let Some(Entry::Partial(partial)) = index.get("big.bin") else {
        panic!("{:?}", index.get("big.bin"));
    };
    // Whichever of the three got through, the last being shorter.
    let stored = partial.stored();
    let last = data.len() as u64 % (1 << 20);
    assert!(stored == 1 << 20 || stored == last, "{stored}");

    // It cannot be downloaded yet, which is said rather than ignored.
    let to = user_folder("unfinished-to");
    let report = computer.download("big.bin", &to, 0);
    assert_eq!(report.failures.len(), 1);

    let plan = scan(&[path], "", &index);
    assert_eq!((plan.resumed, plan.already), (1, 0));
    assert_eq!(plan.batch.total(), data.len() as u64 - stored);
    let (index, report) = computer.upload(plan);
    assert_eq!(report.title, "big.bin is stored");
    assert_eq!(index.entries().count(), 1);
    computer.download("big.bin", &to, data.len() as u64);
    assert!(std::fs::read(to.join("big.bin")).unwrap() == data);
}

#[test]
fn a_repository_added_on_github_is_picked_up_by_itself() {
    let github = GitHub::start();
    github.state().repositories.clear();
    let mut computer = Computer::new(&github, "picked-up");
    let Screen::Repos { repos, access_url } = computer.connect() else {
        panic!("expected repositories");
    };
    assert!(repos.is_empty());
    assert!(access_url.ends_with("/permissions?suggested_target_id=42"));

    assert!(computer.all(Command::CheckRepos).is_empty(), "nothing new");
    github.state().repositories = vec![repository("me/vault", true)];
    let screen = computer.go(Command::CheckRepos);
    assert!(matches!(screen, Screen::NewPassphrase { .. }));

    // A late check must not pull the user back.
    github.state().repositories.clear();
    assert!(computer.all(Command::CheckRepos).is_empty());

    // With several there is a choice to make.
    computer.go(Command::ChangeRepo);
    github.state().repositories = vec![repository("me/vault", true), repository("me/b", true)];
    let Screen::Repos { repos, .. } = computer.go(Command::CheckRepos) else {
        panic!("expected repositories");
    };
    assert_eq!(repos.len(), 2);
    let Screen::Repos { access_url, .. } = computer.go(Command::ListRepos) else {
        panic!("expected repositories");
    };
    assert_eq!(access_url, INSTALL_URL);
}

#[test]
fn storage_settings_are_kept_in_the_vault() {
    let github = GitHub::start();
    let mut computer = Computer::new(&github, "storage");
    set_up(&mut computer);
    github
        .state()
        .repositories
        .extend([repository("me/more", true), repository("me/public", false)]);
    let screen = computer.go(Command::FindSpare);
    let Screen::Open { storage, spare, .. } = screen else {
        panic!("{screen:?}");
    };
    assert_eq!(storage.repos[0].limit, DEFAULT_LIMIT);
    assert_eq!(storage.split.per_release, 1000);
    assert_eq!(spare, Some(vec!["me/more".to_owned()]));

    computer.go(Command::AddRepo("me/more".into()));
    let split = Split {
        per_release: 3,
        fill: Fill::Evenly,
    };
    computer.go(Command::SetSplit(split));
    let raise = |limit| Command::SetLimit { repo: HOME, limit };
    let (screen, _) = computer.fails(raise(MAX_LIMIT + 1));
    assert_eq!(opened(screen).1.repos[0].limit, DEFAULT_LIMIT);
    let changed = opened(computer.go(raise(MAX_LIMIT))).1;

    let mut other = Computer::new(&github, "storage-2");
    other.connect();
    other.go(choose());
    let found = opened(other.go(Command::Unlock(secret(PASSPHRASE)))).1;
    assert_eq!(found, changed);
    assert_eq!(found.repos[0].limit, MAX_LIMIT);
    assert_eq!(found.repos[1].limit, DEFAULT_LIMIT);
    assert_eq!(found.split, split);

    // A repository with a vault of its own leaves the open one alone.
    let files = [("vault.json".to_owned(), b"{}".to_vec())];
    let mut state = github.state();
    state.repositories.push(repository("me/other", true));
    let taken = state.others.entry("me/other".into()).or_default();
    taken.commits.push(files.into());
    drop(state);
    computer.go(Command::FindSpare);
    let (screen, problem) = computer.fails(Command::AddRepo("me/other".into()));
    assert!(problem.contains("vault of its own"), "{problem}");
    assert_eq!(opened(screen).1.repos.len(), 2);
}

#[test]
fn repositories_can_be_removed_and_can_replace_a_lost_one() {
    let github = GitHub::start();
    let mut computer = Computer::new(&github, "repos-come-and-go");
    set_up(&mut computer);
    let more = ["me/b", "me/c"].map(|name| repository(name, true));
    github.state().repositories.extend(more);
    computer.go(Command::FindSpare);
    computer.go(Command::AddRepo("me/b".into()));
    let (_, storage, _) = opened(computer.go(Command::AddRepo("me/c".into())));
    let job = Arc::new(Job::empty("me/c", 0));
    let id = storage.repos[2].id;
    let (_, storage, report) = opened(computer.go(Command::RemoveRepo(id, job)));
    assert_eq!(report.unwrap().title, "me/c is removed");
    assert_eq!(storage.repos.len(), 2);

    // Choosing the extra repository leads to the main one, while there is one.
    let mut other = Computer::new(&github, "repos-come-and-go-2");
    other.connect();
    assert_eq!(other.go(Command::ChooseRepo("me/b".into())), unlock());

    github.state().repositories.remove(0);
    other.go(Command::ListRepos);
    let screen = other.go(Command::ChooseRepo("me/b".into()));
    let restoring = Screen::Unlock {
        repo: "me/b".into(),
        lost: Some("me/vault".into()),
    };
    assert_eq!(screen, restoring);
    let (screen, _) = other.fails(Command::Unlock(secret("wrong")));
    assert_eq!(screen, restoring);
    let (_, storage, _) = opened(other.go(Command::Unlock(secret(PASSPHRASE))));
    assert_eq!(storage.repos.len(), 1);
    assert_eq!(storage.repos[0].name, "me/b");
    // Remembered as an ordinary vault.
    other.restart(&github);
    let screen = other.go(Command::Unlock(secret(PASSPHRASE)));
    assert_eq!(opened(screen).1, storage);
}

#[test]
fn two_ghvaults_on_one_computer_take_turns() {
    let github = GitHub::start();
    let mut window = Computer::new(&github, "turns");
    set_up(&mut window);
    let mut terminal = start(&github, &window.folders);
    let mut run = |command| {
        let mut views = Vec::new();
        terminal.handle(command, &mut |view| views.push(view));
        views.pop().unwrap()
    };
    assert_eq!(run(Command::Start).problem, None);
    let view = run(Command::Unlock(secret(PASSPHRASE)));
    assert_eq!(view.problem, None);

    // The login is renewed in one, and each renewal works once.
    let expire = || github.clock.sleep(Duration::from_secs(9 * 3600));
    expire();
    let split = Split {
        per_release: 7,
        ..Split::default()
    };
    assert_eq!(run(Command::SetSplit(split)).problem, None);
    expire();
    assert_eq!(run(Command::SetSplit(Split::default())).problem, None);
    let limit = Command::SetLimit {
        repo: HOME,
        limit: 5,
    };
    let storage = opened(window.go(limit)).1;
    assert_eq!(storage.split, Split::default());

    let held = window.folders.lock(false).unwrap();
    let (screen, problem) = window.fails(Command::SetSplit(split));
    assert!(problem.contains("busy elsewhere"), "{problem}");
    assert_eq!(opened(screen).1, storage, "nothing was lost");
    drop(held);
    window.go(Command::SetSplit(split));
}
