//! GHVault for terminals and scripts. It uses the same vaults and login as the
//! desktop app.

mod args;
mod credential;
mod terminal;

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use serde_json::{Value, json};
use vault_core::{
    github::pace::Cancel,
    index::{Entry, Index, check_path},
    storage::{Fill, RepoSpace, Split, Storage},
};
use vault_session::{
    flow::{Command, Flow, Screen, Secret},
    local::{self, bytes_to_download},
    passphrase,
    text::{count, name, parent, size},
    transfer::{Job, Report},
};

pub use args::Args;
use args::{Action, FillChoice, RepoAction};
pub use terminal::{Ask, Terminal, Watch};

type Result<T> = std::result::Result<T, String>;

/// How a run that did not fail ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Done,
    /// Finished, but some files were left out.
    LeftOut,
}

impl From<End> for ExitCode {
    fn from(end: End) -> Self {
        match end {
            End::Done => Self::SUCCESS,
            // 1 is a failure, and 2 a mistake in the arguments.
            End::LeftOut => Self::from(3),
        }
    }
}

/// Carries out one command. What was asked for goes to `out`, and everything
/// else to the user through `ask`.
pub fn run(args: Args, mut flow: Flow, ask: &mut dyn Ask, out: &mut dyn Write) -> Result<End> {
    if args.wait {
        flow.be_patient();
    }
    let mut cli = Cli {
        args: &args,
        flow,
        ask,
        out,
    };
    match &args.action {
        Action::Login { repo, restore } => cli.login(repo.as_deref(), *restore),
        Action::Create { repo } => cli.create(repo),
        Action::Logout => {
            cli.go(Command::SignOut)?;
            cli.ask.say("Signed out. Your vault is still on GitHub.");
            Ok(End::Done)
        }
        Action::Ls { folder, all } => cli.list(folder, *all),
        Action::Status => cli.status(),
        Action::Add { paths, to } => cli.add(paths, to),
        Action::Get { paths, to } => cli.get(paths, to),
        Action::Rm { paths, yes } => cli.remove(paths, *yes),
        Action::Mv { from, to } => cli.rename(from, to),
        Action::Compact => cli.compact(),
        Action::Repo { action } => cli.repo(action),
    }
}

struct Cli<'a> {
    args: &'a Args,
    flow: Flow,
    ask: &'a mut dyn Ask,
    out: &'a mut dyn Write,
}

/// An open vault.
struct Open {
    repo: String,
    index: Arc<Index>,
    storage: Storage,
    report: Option<Report>,
    reveal: Vec<String>,
    waste: u64,
    spare: Vec<String>,
}

/// Paths in a vault have no slash at either end, but people type them.
fn tidy(path: &str) -> &str {
    path.trim_matches('/')
}

fn gib(bytes: u64) -> u64 {
    bytes >> 30
}

impl Cli<'_> {
    /// Carries out a command, and returns where it led.
    fn go(&mut self, command: Command) -> Result<Screen> {
        let mut last = None;
        let ask = &mut *self.ask;
        self.flow.handle(command, &mut |view| {
            if let Screen::Code { code, address } = &view.screen {
                ask.say(&format!("Open {address} and enter the code {code}"));
            }
            last = Some(view);
        });
        let view = last.ok_or("Nothing happened.")?;
        match (view.problem, view.screen) {
            (Some(problem), Screen::Connect) => {
                Err(format!("{problem}\nRun `ghvault-cli login` to connect."))
            }
            (Some(problem), _) => Err(problem),
            (None, screen) => Ok(screen),
        }
    }

    fn open(&mut self, command: Command) -> Result<Open> {
        match self.go(command)? {
            Screen::Open {
                repo,
                index,
                storage,
                spare,
                report,
                reveal,
                waste,
            } => Ok(Open {
                repo,
                index,
                storage,
                report,
                reveal,
                waste: waste.map_or(0, |w| w.frees),
                spare: spare.unwrap_or_default(),
            }),
            _ => Err("The vault did not open.".into()),
        }
    }

    fn credential(&mut self) -> Result<Command> {
        let what = match self.args.recovery_key {
            true => "Recovery key: ",
            false => "Passphrase: ",
        };
        let secret = match credential::given(self.args)? {
            Some(secret) => secret,
            None => self.ask.secret(what)?,
        };
        Ok(match self.args.recovery_key {
            true => Command::UnlockWithRecoveryKey(secret),
            false => Command::Unlock(secret),
        })
    }

    /// Opens the vault that this computer used last.
    fn unlock(&mut self) -> Result<Open> {
        match self.go(Command::Start)? {
            Screen::Unlock { .. } => {
                let unlock = self.credential()?;
                self.open(unlock)
            }
            _ => Err("No vault has been set up here. Run `ghvault-cli login` first.".into()),
        }
    }

    /// Signs in to GitHub and picks a repository.
    fn choose(&mut self, wanted: Option<&str>) -> Result<Screen> {
        // A login for a vault that is still locked cannot be used.
        let cancel = Cancel::default();
        self.ask.on_interrupt(&cancel);
        let repos = match self.go(Command::Connect(cancel.clone()))? {
            Screen::Repos { repos, access_url } => (repos, access_url),
            // A vault is known, but another one may be wanted.
            Screen::Unlock { .. } => match self.go(Command::ListRepos)? {
                Screen::Repos { repos, access_url } => (repos, access_url),
                _ => return Err("Your repositories could not be listed.".into()),
            },
            _ => return Err("Signing in was cancelled.".into()),
        };
        let (repos, access_url) = repos;
        let names: Vec<String> = repos
            .into_iter()
            .filter(|r| r.private)
            .map(|r| r.name)
            .collect();
        let name = match (wanted, &names[..]) {
            (_, []) => {
                return Err(format!(
                    "GHVault can't use any private repository yet. Create one at \
                     https://github.com/new, give GHVault access to it at {access_url}, and try \
                     again."
                ));
            }
            (Some(wanted), names) => names.iter().find(|n| *n == wanted).ok_or_else(|| {
                format!(
                    "GHVault has no access to a private repository called {wanted}. Change that \
                     at {access_url}. It can use: {}",
                    names.join(", ")
                )
            })?,
            (None, [one]) => one,
            (None, many) => {
                return Err(format!("Say which repository to use: {}", many.join(", ")));
            }
        };
        self.go(Command::ChooseRepo(name.clone()))
    }

    fn login(&mut self, repo: Option<&str>, restore: bool) -> Result<End> {
        match self.choose(repo)? {
            Screen::Unlock {
                lost: Some(main), ..
            } if !restore => Err(format!(
                "The main repository of this vault, {main}, can't be found. If it still exists, \
                 give GHVault access to it. If it is lost, add --restore to make this repository \
                 the main one. Files that were only in the lost one can't be recovered."
            )),
            Screen::Unlock { .. } => {
                let unlock = self.credential()?;
                let open = self.open(unlock)?;
                self.ask.say(&format!("{} is ready to use.", open.repo));
                Ok(End::Done)
            }
            Screen::NewPassphrase { repo } => Err(format!(
                "There is no vault in {repo}. Run `ghvault-cli create {repo}` to make one."
            )),
            _ => Err("That repository can't be used.".into()),
        }
    }

    fn create(&mut self, repo: &str) -> Result<End> {
        if self.args.recovery_key {
            return Err("A new vault needs a passphrase. It gets its own recovery key.".into());
        }
        match self.choose(Some(repo))? {
            Screen::NewPassphrase { .. } => {}
            _ => return Err(format!("{repo} already has a vault. Use `login` instead.")),
        }
        let secret = match credential::given(self.args)? {
            Some(secret) => secret,
            None => self.new_passphrase()?,
        };
        let Screen::RecoveryKey { repo, key } = self.go(Command::CreateVault(secret))? else {
            return Err("The vault was not created.".into());
        };
        self.ask.say(&format!(
            "{repo} is ready to use. This is its recovery key, which opens the vault without the \
             passphrase. It is shown only now, so keep it somewhere safe:"
        ));
        match self.args.json {
            true => self.print(&json!({ "repository": repo, "recovery_key": key.as_str() }))?,
            false => self.line(&key)?,
        }
        self.go(Command::RecoveryKeySaved)?;
        Ok(End::Done)
    }

    fn new_passphrase(&mut self) -> Result<Secret> {
        if let Some(idea) = passphrase::suggest() {
            self.ask.say(&format!(
                "The passphrase encrypts everything, and nobody can reset it. For example: {}",
                *idea
            ));
        }
        let first = self.ask.secret("New passphrase: ")?;
        if !passphrase::is_strong(&first) {
            return Err("Please choose a stronger passphrase.".into());
        }
        match self.ask.secret("The same again: ")? == first {
            true => Ok(first),
            false => Err("Those were not the same.".into()),
        }
    }

    fn line(&mut self, text: &str) -> Result<()> {
        writeln!(self.out, "{text}").map_err(|e| e.to_string())
    }

    fn print(&mut self, value: &Value) -> Result<()> {
        self.line(&format!("{value:#}"))
    }

    fn list(&mut self, folder: &str, all: bool) -> Result<End> {
        let open = self.unlock()?;
        let folder = tidy(folder);
        if !folder.is_empty() && !open.index.is_used(folder) {
            return Err(format!("{folder} is not in the vault."));
        }
        let rows = rows(&open.index, folder, all);
        if self.args.json {
            let rows: Vec<Value> = rows.iter().map(ListRow::json).collect();
            self.print(&rows.into())?;
            return Ok(End::Done);
        }
        let sizes: Vec<String> = rows.iter().map(|r| size(r.size)).collect();
        let width = sizes.iter().map(String::len).max().unwrap_or(0);
        for (row, size) in rows.iter().zip(sizes) {
            let end = match (row.folder, row.unfinished) {
                (true, _) => "/",
                (_, true) => "  (unfinished)",
                _ => "",
            };
            self.line(&format!("{size:>width$}  {}{end}", printable(&row.path)))?;
        }
        Ok(End::Done)
    }

    fn status(&mut self) -> Result<End> {
        let open = self.unlock()?;
        let files = open.index.entries();
        let files = files.filter(|(_, e)| !matches!(e, Entry::Folder)).count();
        let split = open.storage.split;
        let evenly = split.fill == Fill::Evenly;
        if self.args.json {
            let repos = open.storage.repos.iter().map(|r| {
                json!({
                    "name": r.name, "main": r.id == vault_core::storage::HOME,
                    "used": r.used, "limit": r.limit, "releases": r.releases,
                    "reachable": r.reachable,
                })
            });
            let status = json!({
                "vault": open.repo, "files": files, "repositories": repos.collect::<Vec<_>>(),
                "fill": if evenly { "evenly" } else { "in-order" },
                "assets_per_release": split.per_release, "compacting_frees": open.waste,
            });
            self.print(&status)?;
            return Ok(End::Done);
        }
        self.line(&format!("{}: {}", open.repo, count(files, "file")))?;
        for repo in &open.storage.repos {
            let state = match repo.reachable {
                true => format!(
                    "{} of {} in {}",
                    size(repo.used),
                    size(repo.limit),
                    count(repo.releases, "release")
                ),
                false => "can't be reached".into(),
            };
            self.line(&format!("  {}: {state}", repo.name))?;
        }
        let fill = match evenly {
            true => "spread evenly",
            false => "one repository at a time",
        };
        let most = split.per_release;
        self.line(&format!(
            "New files: {fill}, up to {most} assets in a release"
        ))?;
        if open.waste > 0 {
            self.line(&format!("Compacting would free {}", size(open.waste)))?;
        }
        Ok(End::Done)
    }

    /// Starts something slow, showing how it goes, and says how it ended.
    fn transfer(&mut self, job: Arc<Job>, command: Command) -> Result<End> {
        self.ask.on_interrupt(&job.cancel);
        let watching = self.ask.watch(&job);
        let result = self.open(command);
        drop(watching);
        let report = result?.report.ok_or("Nothing happened.")?;
        for failure in &report.failures {
            let line = format!("Left out {}: {}", failure.path, failure.reason);
            self.ask.say(&printable(&line));
        }
        let text = format!("{}. {}", report.title, report.note);
        if self.args.json {
            let left_out = report
                .failures
                .iter()
                .map(|f| json!({ "path": f.path, "reason": f.reason }));
            let left_out: Vec<Value> = left_out.collect();
            self.print(
                &json!({ "complete": report.complete, "message": text, "left_out": left_out }),
            )?;
        }
        match (report.complete, report.failures.is_empty()) {
            (false, _) => Err(text),
            (true, all) => {
                self.ask.say(&text);
                Ok(if all { End::Done } else { End::LeftOut })
            }
        }
    }

    fn add(&mut self, paths: &[PathBuf], to: &str) -> Result<End> {
        // Find mistakes before asking for the passphrase.
        let picks: Result<Vec<PathBuf>> = paths.iter().map(|p| pick(p)).collect();
        let picks = picks?;
        let to = tidy(to);
        if !to.is_empty() {
            check_path(to).map_err(|_| format!("{to} can't be used as a folder."))?;
        }
        let open = self.unlock()?;
        let is_file = |path: &str| {
            let entry = open.index.get(path);
            matches!(entry, Some(Entry::File(_) | Entry::Partial(_)))
        };
        let mut above = to.match_indices('/').map(|(i, _)| &to[..i]);
        if is_file(to) || above.any(is_file) {
            return Err(format!("{to} is not a folder in the vault."));
        }
        let cancel = Cancel::default();
        self.ask.on_interrupt(&cancel);
        let plan = local::plan(&picks, to, &open.index, &cancel).map_err(|e| e.to_string())?;
        if plan.already > 0 {
            let files = count(plan.already, "file");
            self.ask.say(&format!("Already in the vault: {files}."));
        }
        if plan.is_empty() && plan.skipped.is_empty() {
            if self.args.json {
                let message = "Nothing new to add.";
                self.print(&json!({ "complete": true, "message": message, "left_out": [] }))?;
            }
            self.ask.say("Nothing new to add.");
            return Ok(End::Done);
        }
        if !open.storage.fits(&plan.batch.stored_sizes()) {
            return Err(format!(
                "There is no room for {} within the limits of your repositories. Raise one with \
                 `ghvault-cli repo limit`, or add one with `ghvault-cli repo add`.",
                size(plan.batch.total())
            ));
        }
        let job = Arc::new(Job::upload(&plan.name, &plan.batch));
        self.transfer(job.clone(), Command::Upload(plan, job))
    }

    fn in_vault(&self, open: &Open, paths: &[String]) -> Result<Vec<String>> {
        let paths = paths.iter().map(|path| {
            let path = tidy(path);
            match !path.is_empty() && open.index.is_used(path) {
                true => Ok(path.to_owned()),
                false => Err(format!("{path} is not in the vault.")),
            }
        });
        paths.collect()
    }

    fn get(&mut self, paths: &[String], to: &Path) -> Result<End> {
        let to = std::path::absolute(to).map_err(|e| e.to_string())?;
        let open = self.unlock()?;
        let paths = self.in_vault(&open, paths)?;
        let name = match &paths[..] {
            [one] => name(one).to_owned(),
            many => count(many.len(), "item"),
        };
        let job = Job::download(&name, bytes_to_download(&open.index, &paths));
        let job = Arc::new(job);
        self.transfer(job.clone(), Command::Download { paths, to, job })
    }

    fn sure(&mut self, yes: bool, question: &str) -> Result<()> {
        match yes || self.ask.confirm(question)? {
            true => Ok(()),
            false => Err("Nothing was changed.".into()),
        }
    }

    fn remove(&mut self, paths: &[String], yes: bool) -> Result<End> {
        let open = self.unlock()?;
        let paths = self.in_vault(&open, paths)?;
        let files = paths.iter().flat_map(|path| {
            let inside = open.index.under(path).map(|(path, _)| path);
            open.index
                .get(path)
                .map(|_| path.as_str())
                .into_iter()
                .chain(inside)
        });
        let files: std::collections::BTreeSet<&str> = files
            .filter(|p| !matches!(open.index.get(p), Some(Entry::Folder)))
            .collect();
        let files = count(files.len(), "file");
        let what = printable(&paths.join(", "));
        self.sure(yes, &format!("Delete {what} ({files}) for good?"))?;
        self.open(Command::Remove(paths))?;
        self.ask.say("Deleted.");
        Ok(End::Done)
    }

    fn rename(&mut self, from: &[String], to: &str) -> Result<End> {
        let open = self.unlock()?;
        let from = self.in_vault(&open, from)?;
        let is_folder = |path: &str| {
            path.is_empty()
                || matches!(open.index.get(path), Some(Entry::Folder))
                || open.index.under(path).next().is_some()
        };
        let into = to.ends_with('/') || is_folder(tidy(to));
        let to = tidy(to);
        if !to.is_empty() {
            check_path(to).map_err(|_| format!("{to} can't be used as a name."))?;
        }
        if into {
            let folder = to.to_owned();
            self.open(Command::MoveInto {
                paths: from,
                folder,
            })?;
        } else {
            let [from] = &from[..] else {
                return Err(format!("{to} is not a folder in the vault."));
            };
            if open.index.is_used(to) {
                return Err(format!("{to} is already in the vault."));
            }
            let mut path = from.clone();
            if parent(from) != parent(to) {
                let folder = parent(to).to_owned();
                let paths = vec![path];
                let moved = self.open(Command::MoveInto { paths, folder })?;
                path = moved.reveal.into_iter().next().unwrap_or_default();
            }
            if name(&path) != name(to) {
                let name = name(to).to_owned();
                self.open(Command::Rename { path, name })?;
            }
        }
        self.ask.say("Moved.");
        Ok(End::Done)
    }

    fn compact(&mut self) -> Result<End> {
        self.unlock()?;
        // How much there is to move is known only once it has looked again.
        let job = Arc::new(Job::compact(0));
        self.transfer(job.clone(), Command::Compact(job))
    }

    fn repo(&mut self, action: &RepoAction) -> Result<End> {
        let open = self.unlock()?;
        let find = |name: &str| -> Result<RepoSpace> {
            let mut repos = open.storage.repos.iter();
            let found = repos.find(|r| r.name == name).cloned();
            found.ok_or_else(|| format!("{name} is not one of this vault's repositories."))
        };
        match action {
            RepoAction::Add { name, limit } => {
                let spare = self.open(Command::FindSpare)?.spare;
                if !spare.contains(name) {
                    return Err(format!(
                        "{name} can't be added. It has to be a private repository that GHVault \
                         has access to and that this vault does not use yet. Those are: {}",
                        match spare.is_empty() {
                            true => "none".into(),
                            false => spare.join(", "),
                        }
                    ));
                }
                let added = self.open(Command::AddRepo(name.clone()))?;
                let repo = added.storage.repos.iter().find(|r| r.name == *name);
                if let (Some(limit), Some(repo)) = (*limit, repo) {
                    let repo = repo.id;
                    self.open(Command::SetLimit { repo, limit })?;
                }
                self.ask.say(&format!("{name} is added."));
            }
            RepoAction::Remove { name, yes } => {
                let repo = find(name)?;
                if repo.id == vault_core::storage::HOME {
                    return Err("The vault's main repository can't be removed.".into());
                }
                let used = size(repo.used);
                self.sure(
                    *yes,
                    &format!("Move {used} out of {name} into your other repositories?"),
                )?;
                let job = Arc::new(Job::empty(name, repo.used));
                return self.transfer(job.clone(), Command::RemoveRepo(repo.id, job));
            }
            RepoAction::Limit { name, limit } => {
                let repo = find(name)?.id;
                let limit = *limit;
                self.open(Command::SetLimit { repo, limit })?;
                self.ask
                    .say(&format!("{name} can now hold up to {} GiB.", gib(limit)));
            }
            RepoAction::Split { fill, per_release } => {
                let now = open.storage.split;
                let split = Split {
                    fill: match fill {
                        None => now.fill,
                        Some(FillChoice::InOrder) => Fill::InOrder,
                        Some(FillChoice::Evenly) => Fill::Evenly,
                    },
                    per_release: per_release.unwrap_or(now.per_release),
                };
                self.open(Command::SetSplit(split))?;
                self.ask.say("Saved. This applies to new files.");
            }
        }
        Ok(End::Done)
    }
}

/// A file or folder to add, in a form that ends with its name.
fn pick(path: &Path) -> Result<PathBuf> {
    let problem = |e: std::io::Error| format!("{}: {e}", path.display());
    std::fs::metadata(path).map_err(problem)?;
    match path.file_name() {
        Some(_) => Ok(path.to_owned()),
        // Such as `.` or `..`.
        None => path.canonicalize().map_err(problem),
    }
}

/// Names can hold characters that would do things to a terminal.
fn printable(text: &str) -> String {
    let plain = |c: char| if c.is_control() { '\u{fffd}' } else { c };
    text.chars().map(plain).collect()
}

struct ListRow {
    path: String,
    folder: bool,
    unfinished: bool,
    size: u64,
    modified: Option<i64>,
}

impl ListRow {
    fn json(&self) -> Value {
        json!({
            "path": self.path, "folder": self.folder, "unfinished": self.unfinished,
            "size": self.size, "modified": self.modified,
        })
    }
}

/// What is in a folder, or in it at any depth, with whole paths. A file is
/// listed by itself.
fn rows(index: &Index, folder: &str, all: bool) -> Vec<ListRow> {
    let row = |path: &str, entry: &Entry| {
        let (size, modified) = match entry {
            Entry::Folder => (0, None),
            Entry::File(file) => (file.size, Some(file.modified)),
            Entry::Partial(partial) => (partial.stored(), Some(partial.modified)),
        };
        ListRow {
            path: path.to_owned(),
            folder: matches!(entry, Entry::Folder),
            unfinished: matches!(entry, Entry::Partial(_)),
            size,
            modified,
        }
    };
    if let Some(entry @ (Entry::File(_) | Entry::Partial(_))) = index.get(folder) {
        return vec![row(folder, entry)];
    }
    let start = match folder {
        "" => 0,
        _ => folder.len() + 1,
    };
    let mut rows: Vec<ListRow> = Vec::new();
    for (path, entry) in index.under(folder) {
        match path[start..].find('/').filter(|_| !all) {
            None => rows.push(row(path, entry)),
            Some(end) => {
                let path = &path[..start + end];
                let bytes = row(path, entry).size;
                match rows.iter_mut().rev().find(|r| r.path == path) {
                    Some(known) => known.size += bytes,
                    None => rows.push(ListRow {
                        path: path.to_owned(),
                        folder: true,
                        unfinished: false,
                        size: bytes,
                        modified: None,
                    }),
                }
            }
        }
    }
    rows
}
