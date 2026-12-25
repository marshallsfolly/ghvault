//! Whole runs of the command line, against the stand-in for GitHub. Each one
//! starts afresh, as it would in a terminal.

#[path = "../../vault-core/tests/common/github.rs"]
#[allow(dead_code)]
mod github;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use clap::Parser;
use github::{GitHub, repository};
use serde_json::Value;
use vault_cli::{Args, Ask, End, Watch, run};
use vault_core::{github::pace::Cancel, login::LoginFile};
use vault_session::{
    flow::{Flow, Secret},
    storage::Folders,
    transfer::Job,
};

const PASSPHRASE: &str = "orbit velvet canyon mango thirteen";

/// Someone who types these answers, and nothing else.
#[derive(Default)]
struct Person {
    secrets: Vec<&'static str>,
    agrees: Option<bool>,
    heard: String,
}

impl Ask for Person {
    fn secret(&mut self, _: &str) -> Result<Secret, String> {
        match self.secrets.is_empty() {
            true => Err("nobody is there".into()),
            false => Ok(self.secrets.remove(0).to_owned().into()),
        }
    }
    fn confirm(&mut self, _: &str) -> Result<bool, String> {
        self.agrees.ok_or("nobody is there".into())
    }
    fn say(&mut self, text: &str) {
        self.heard += text;
        self.heard += "\n";
    }
    fn watch(&mut self, _: &Arc<Job>) -> Option<Watch> {
        None
    }
    fn on_interrupt(&mut self, _: &Cancel) {}
}

struct Computer {
    github: GitHub,
    dir: PathBuf,
}

impl Computer {
    fn new(name: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join("cli")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pass"), format!("{PASSPHRASE}\nnotes\n")).unwrap();
        Self {
            github: GitHub::start(),
            dir,
        }
    }

    fn folders(&self) -> Folders {
        Folders {
            settings: self.dir.join("settings"),
            index: self.dir.join("index"),
            login: self.dir.join("login"),
            lock: self.dir.join("lock"),
        }
    }

    fn person(&self, person: &mut Person, args: &[&str]) -> (Result<End, String>, String) {
        let folders = self.folders();
        let login = LoginFile::new(folders.login.clone());
        let client = self.github.client_with(Box::new(login.clone()), None);
        let flow = Flow::new(client, folders, login);
        let args = Args::try_parse_from([&["ghvault-cli"], args].concat()).unwrap();
        let mut out = Vec::new();
        let end = run(args, flow, person, &mut out);
        (end, String::from_utf8(out).unwrap())
    }

    /// Runs without anyone there, with the passphrase from a file.
    fn script(&self, args: &[&str]) -> (Result<End, String>, String) {
        let file = self.dir.join("pass");
        let start = ["--passphrase-file", file.to_str().unwrap()];
        self.person(&mut Person::default(), &[&start, args].concat())
    }

    fn ok(&self, args: &[&str]) -> String {
        let (end, out) = self.script(args);
        assert_eq!(end, Ok(End::Done), "{args:?}");
        out
    }

    fn fails(&self, args: &[&str]) -> String {
        self.script(args).0.unwrap_err()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.ok(&[&["--json"], args].concat())).unwrap()
    }

    fn write(&self, path: &str, bytes: &[u8]) -> String {
        let path = self.dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        path.to_str().unwrap().to_owned()
    }
}

fn read(folder: &Path, path: &str) -> Vec<u8> {
    std::fs::read(folder.join(path)).unwrap()
}

#[test]
fn a_vault_can_be_used_from_scripts() {
    let computer = Computer::new("scripts");
    assert!(computer.fails(&["ls"]).contains("ghvault-cli login"));
    let key = computer.ok(&["create", "me/vault"]);
    assert!(computer.fails(&["create", "me/vault"]).contains("already"));

    computer.write("mine/a.txt", b"first");
    computer.write("mine/deep/b.txt", b"second");
    let mine = computer.dir.join("mine");
    let mine = mine.to_str().unwrap();
    computer.ok(&["add", mine, "--to", "/backup/"]);
    assert_eq!(computer.ok(&["ls"]), "11 bytes  backup/\n");
    let list = computer.ok(&["ls", "/backup/mine"]);
    assert_eq!(
        list,
        "5 bytes  backup/mine/a.txt\n6 bytes  backup/mine/deep/\n"
    );
    let all = computer.json(&["ls", "--all"]);
    let paths: Vec<_> = all.as_array().unwrap().iter().map(|r| &r["path"]).collect();
    assert_eq!(paths, ["backup/mine/a.txt", "backup/mine/deep/b.txt"]);

    // A nightly run stores only what is new, and replaces nothing.
    let assets = computer.github.state().data_assets().count();
    let report = computer.json(&["add", mine, "--to", "backup"]);
    assert_eq!(report["message"], "Nothing new to add.");
    assert_eq!(computer.github.state().data_assets().count(), assets);
    computer.write("mine/a.txt", b"changed!");
    computer.ok(&["add", mine, "--to", "backup"]);

    let to = computer.dir.join("restored");
    let to_text = to.to_str().unwrap();
    computer.ok(&["get", "backup/mine", "--to", to_text]);
    assert_eq!(read(&to, "mine/a.txt"), b"first");
    assert_eq!(read(&to, "mine/a (2).txt"), b"changed!");
    assert_eq!(read(&to, "mine/deep/b.txt"), b"second");

    // The recovery key works too.
    computer.write("pass", key.as_bytes());
    let files = computer.json(&["--recovery-key", "status"]);
    assert_eq!(files["files"], 3);
}

#[test]
fn files_can_be_moved_and_deleted() {
    let computer = Computer::new("moving");
    computer.ok(&["create", "me/vault"]);
    for name in ["a", "b", "c"] {
        let path = computer.write(name, name.as_bytes());
        computer.ok(&["add", &path]);
    }
    computer.ok(&["mv", "a", "b", "old/"]);
    computer.ok(&["mv", "old/a", "new/name"]);
    computer.ok(&["mv", "c", "d"]);
    let list = || {
        let rows = computer.json(&["ls", "-a"]);
        let rows = rows.as_array().unwrap().iter();
        rows.map(|r| r["path"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(list(), ["d", "new/name", "old/b"]);
    assert!(computer.fails(&["mv", "d", "old/b"]).contains("already"));
    assert!(computer.fails(&["mv", "missing", "x"]).contains("not in"));
    assert!(computer.fails(&["rm", "missing"]).contains("not in"));

    // Nothing is deleted without someone saying so.
    assert!(computer.fails(&["rm", "d"]).contains("nobody"));
    let mut person = Person {
        secrets: vec![PASSPHRASE],
        agrees: Some(false),
        ..Person::default()
    };
    assert!(computer.person(&mut person, &["rm", "d"]).0.is_err());
    assert_eq!(list().len(), 3);
    computer.ok(&["rm", "--yes", "d", "old"]);
    assert_eq!(list(), ["new/name"]);
    computer.ok(&["compact"]);
    let to = computer.dir.join("to");
    computer.ok(&["get", "new/name", "--to", to.to_str().unwrap()]);
    assert_eq!(read(&to, "name"), b"a");
}

#[test]
fn repositories_are_managed_from_the_command_line() {
    let computer = Computer::new("repos");
    computer.ok(&["create", "me/vault"]);
    let more = repository("me/more", true);
    computer.github.state().repositories.push(more);
    assert!(
        computer
            .fails(&["repo", "add", "me/other"])
            .contains("me/more")
    );
    computer.ok(&["repo", "add", "me/more", "--limit", "2TiB"]);
    computer.ok(&["repo", "limit", "me/vault", "0"]);
    computer.ok(&["repo", "split", "--fill", "evenly", "--per-release", "5"]);
    let status = computer.json(&["status"]);
    assert_eq!(status["repositories"][0]["limit"], 0);
    assert_eq!(status["repositories"][1]["limit"], 2_u64 << 40);
    assert_eq!(status["fill"], "evenly");
    assert_eq!(status["assets_per_release"], 5);

    let file = computer.write("f", b"there");
    computer.ok(&["add", &file]);
    assert!(computer.json(&["status"])["repositories"][1]["used"].as_u64() > Some(0));
    computer.ok(&["repo", "limit", "me/more", "0"]);
    let other = computer.write("g", b"no room");
    assert!(computer.fails(&["add", &other]).contains("repo limit"));
    computer.ok(&["repo", "limit", "me/vault", "1GiB"]);
    assert!(
        computer
            .fails(&["repo", "remove", "me/vault"])
            .contains("main")
    );
    computer.ok(&["repo", "remove", "me/more", "--yes"]);
    let status = computer.json(&["status"]);
    assert_eq!(status["repositories"].as_array().unwrap().len(), 1);
    let to = computer.dir.join("to");
    computer.ok(&["get", "f", "--to", to.to_str().unwrap()]);
    assert_eq!(read(&to, "f"), b"there");
}

#[test]
fn passphrases_come_from_people_files_and_commands() {
    let computer = Computer::new("passphrases");
    let mut weak = Person {
        secrets: vec!["password"],
        ..Person::default()
    };
    let create = ["create", "me/vault"];
    assert!(computer.person(&mut weak, &create).0.is_err());
    let mut typo = Person {
        secrets: vec![PASSPHRASE, "something else entirely"],
        ..Person::default()
    };
    assert!(computer.person(&mut typo, &create).0.is_err());
    let mut person = Person {
        secrets: vec![PASSPHRASE, PASSPHRASE],
        ..Person::default()
    };
    let (end, key) = computer.person(&mut person, &create);
    assert_eq!(end, Ok(End::Done));
    // The key is a result, and is not repeated among the messages.
    assert!(!person.heard.contains(key.trim()));

    let with = |command: &str| {
        let args = ["--passphrase-command", command, "ls"];
        computer.person(&mut Person::default(), &args).0
    };
    assert_eq!(with(&format!("echo {PASSPHRASE}")), Ok(End::Done));
    assert!(with("echo wrong").unwrap_err().contains("not the right"));
    let failed = with(&format!("echo {PASSPHRASE}&& exit 3")).unwrap_err();
    assert!(failed.contains("failed"), "{failed}");
    assert!(with("exit 0").unwrap_err().contains("no passphrase"));

    // Signing out forgets the login, and signing in again brings it back.
    computer.ok(&["logout"]);
    assert!(computer.fails(&["ls"]).contains("ghvault-cli login"));
    computer.ok(&["login"]);
    computer.ok(&["ls"]);
}

#[test]
#[cfg(unix)]
fn files_that_are_left_out_change_the_exit_code() {
    let computer = Computer::new("left-out");
    computer.ok(&["create", "me/vault"]);
    computer.write("mine/a", b"a");
    let mine = computer.dir.join("mine");
    std::os::unix::fs::symlink("a", mine.join("link")).unwrap();
    let (end, out) = computer.script(&["--json", "add", mine.to_str().unwrap()]);
    assert_eq!(end, Ok(End::LeftOut));
    let report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["complete"], true);
    assert_eq!(report["left_out"].as_array().unwrap().len(), 1);
}
