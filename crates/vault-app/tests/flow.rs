//! Setting up and unlocking, against the stand-in for GitHub.

#[path = "../../vault-core/tests/common/github.rs"]
#[allow(dead_code)]
mod github;

use std::path::PathBuf;

use github::{Fault, GitHub, repository};
use vault_app::{
    flow::{Command, Flow, Screen, Secret, View},
    storage::{Folders, save_recovery_key},
};
use vault_core::{github::pace::Cancel, login::LoginFile};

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
    let Screen::Repos(repos) = &views.last().unwrap().screen else {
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
    assert!(matches!(screen, Screen::Open { files: 0, .. }));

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
    let Screen::Repos(repos) = computer.connect() else {
        panic!("expected repositories");
    };
    assert!(!repos[0].private);
    let (screen, _) = computer.fails(Command::ChooseRepo("me/public".into()));
    assert!(matches!(screen, Screen::Repos(_)));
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
    assert!(matches!(computer.connect(), Screen::Repos(_)));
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
