//! Connects the window to everything else. All of this runs on the UI thread.

use std::{
    cell::RefCell,
    collections::BTreeSet,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use jiff::{Timestamp, tz::TimeZone};
use slint::{CloseRequestResponse, ComponentHandle, Model, ModelRc, SharedString, Timer, VecModel};
use vault_core::{
    compact::Waste,
    github::pace::Cancel,
    index::{Entry, check_path},
    layout::MAX_DATA,
    storage::{Fill, MAX_LIMIT, MAX_PER_RELEASE, Split, Storage},
};
use zeroize::Zeroizing;

use crate::{
    browse::{self, Browser},
    flow::{Command, Screen, View, describe},
    local::{self, Item, Plan},
    passphrase,
    storage::save_recovery_key,
    transfer::{Job, Meter, Report, time_left},
    ui::{
        App, Cell, Confirm, Files, Local, MainWindow, Page, Place, Repo, Row, Space, Stage, Store,
        Transfer,
    },
};

/// How often the progress of a transfer is redrawn.
const TICK: Duration = Duration::from_millis(250);
/// Limits are raised to a multiple of this.
const LIMIT_STEP: u64 = 250 << 30;
/// Squares drawn when confirming an upload.
const MAX_PACKS: usize = 10;

/// What the user is choosing a file or folder for.
#[derive(Default)]
enum Purpose {
    /// Files on this computer, to add to the vault.
    #[default]
    Add,
    /// A folder on this computer, to save these vault paths in.
    Save(Vec<String>),
    /// A folder in the vault, to move these vault paths to.
    Move(Vec<String>),
}

/// What the user is being asked to confirm.
enum Pending {
    Upload(Plan),
    Remove(Vec<String>),
    Compact(Waste),
    /// Takes out a repository by its number and name, after moving this many
    /// bytes.
    RemoveRepo(u64, String, u64),
}

#[derive(Default)]
struct Chooser {
    folder: PathBuf,
    places: Vec<(String, PathBuf)>,
    items: Vec<Item>,
    checked: BTreeSet<usize>,
    purpose: Purpose,
    /// The folder shown when choosing one in the vault.
    vault_folder: String,
    vault_items: Vec<String>,
    /// Which folder was asked for last, to ignore replies that come late.
    request: u32,
}

pub struct Ui {
    send: Box<dyn Fn(Command)>,
    browser: Browser,
    storage: Storage,
    stores: Rc<VecModel<Store>>,
    cells: Rc<VecModel<Cell>>,
    rows: Rc<VecModel<Row>>,
    waste: Option<Waste>,
    job: Option<Arc<Job>>,
    meter: Meter,
    timer: Timer,
    chooser: Chooser,
    pending: Option<Pending>,
    scanning: Cancel,
    login: Cancel,
    /// The user closed the window during a transfer.
    closing: bool,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

/// Runs `f` with the state behind the window, on the UI thread.
pub fn with(f: impl FnOnce(&mut Ui)) {
    UI.with_borrow_mut(|ui| ui.as_mut().map(f));
}

/// Does something slow on another thread, then shows the result.
fn in_background<T: Send + 'static>(
    window: &MainWindow,
    work: impl FnOnce() -> T + Send + 'static,
    then: impl FnOnce(&mut Ui, &MainWindow, T) + Send + 'static,
) {
    let window = window.as_weak();
    std::thread::spawn(move || {
        let result = work();
        // Fails only once the window is gone.
        let _ = window.upgrade_in_event_loop(move |window| with(|ui| then(ui, &window, result)));
    });
}

fn model<T: Clone + 'static>(items: impl IntoIterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(items.into_iter().collect::<VecModel<T>>())
}

/// Makes a model hold `items`. Only what changed is drawn again.
fn update<T: Clone + PartialEq + 'static>(model: &VecModel<T>, items: Vec<T>) {
    if items.len() != model.row_count() {
        return model.set_vec(items);
    }
    for (i, item) in items.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&item) {
            model.set_row_data(i, item);
        }
    }
}

/// Sets up the window. Slow commands go to `send`.
pub fn attach(window: &MainWindow, send: impl Fn(Command) + 'static) {
    let cells = Rc::new(VecModel::default());
    window
        .global::<Files>()
        .set_cells(ModelRc::from(cells.clone()));
    let rows = Rc::new(VecModel::default());
    window
        .global::<Files>()
        .set_rows(ModelRc::from(rows.clone()));
    let stores = Rc::new(VecModel::default());
    window
        .global::<Space>()
        .set_repos(ModelRc::from(stores.clone()));
    UI.set(Some(Ui {
        send: Box::new(send),
        browser: Browser::default(),
        storage: Storage::default(),
        stores,
        cells,
        rows,
        waste: None,
        job: None,
        meter: Meter::default(),
        timer: Timer::default(),
        chooser: Chooser::default(),
        pending: None,
        scanning: Cancel::default(),
        login: Cancel::default(),
        closing: false,
    }));
    connect_setup(window);
    connect_browser(window);

    let weak = window.as_weak();
    window.window().on_close_requested(move || {
        let mut response = CloseRequestResponse::HideWindow;
        with(|ui| {
            // Closing twice means now.
            if let (Some(window), Some(job), false) = (weak.upgrade(), &ui.job, ui.closing) {
                job.cancel.cancel();
                ui.closing = true;
                window.global::<Transfer>().set_stopping(true);
                response = CloseRequestResponse::KeepWindowShown;
            }
        });
        response
    });
}

fn connect_setup(window: &MainWindow) {
    let app = window.global::<App>();
    let command = |make: fn() -> Command| move || with(|ui| (ui.send)(make()));
    let secret = |make: fn(Zeroizing<String>) -> Command| {
        move |text: SharedString| with(|ui| (ui.send)(make(Zeroizing::new(text.into()))))
    };
    app.on_connect(|| {
        with(|ui| {
            ui.login = Cancel::default();
            (ui.send)(Command::Connect(ui.login.clone()));
        });
    });
    app.on_cancel_connect(|| with(|ui| ui.login.cancel()));
    app.on_list_repos(command(|| Command::ListRepos));
    app.on_check_repos(command(|| Command::CheckRepos));
    app.on_choose_repo(|name| with(|ui| (ui.send)(Command::ChooseRepo(name.into()))));
    app.on_create_vault(secret(Command::CreateVault));
    app.on_recovery_key_saved(command(|| Command::RecoveryKeySaved));
    app.on_unlock(secret(Command::Unlock));
    app.on_unlock_with_recovery_key(secret(Command::UnlockWithRecoveryKey));
    app.on_change_repo(command(|| Command::ChangeRepo));
    app.on_sign_out(command(|| Command::SignOut));
    app.on_strength(|text| passphrase::strength(&text));
    app.on_suggest(|| {
        passphrase::suggest()
            .map(|p| p.as_str().into())
            .unwrap_or_default()
    });
    let weak = window.as_weak();
    app.on_save_recovery_key(move |repo, key| {
        let Some(window) = weak.upgrade() else { return };
        let app = window.global::<App>();
        let folder = dirs::document_dir()
            .filter(|d| d.is_dir())
            .or_else(dirs::home_dir);
        let saved = folder
            .ok_or_else(|| std::io::Error::other("this account has no home folder"))
            .and_then(|folder| save_recovery_key(&folder, &repo, &key));
        match saved {
            Ok(path) => {
                app.set_problem("".into());
                app.set_key_file(path.display().to_string().into());
            }
            Err(e) => app.set_problem(format!("The file could not be saved: {e}").into()),
        }
    });
}

fn connect_browser(window: &MainWindow) {
    /// A callback that changes the state and may redraw parts of the window.
    fn on(
        window: &MainWindow,
        act: impl Fn(&mut Ui, &MainWindow) + Clone + 'static,
    ) -> impl Fn() + 'static {
        let weak = window.as_weak();
        move || {
            if let Some(window) = weak.upgrade() {
                with(|ui| act(ui, &window));
            }
        }
    }
    fn on_row(
        window: &MainWindow,
        act: impl Fn(&mut Ui, &MainWindow, usize) + 'static,
    ) -> impl Fn(i32) + 'static {
        let weak = window.as_weak();
        move |row| {
            if let (Some(window), Ok(row)) = (weak.upgrade(), usize::try_from(row)) {
                with(|ui| act(ui, &window, row));
            }
        }
    }

    let files = window.global::<Files>();
    let weak = window.as_weak();
    files.on_select(move |row, toggle, extend| {
        if let (Some(window), Ok(row)) = (weak.upgrade(), usize::try_from(row)) {
            with(|ui| {
                match (toggle, extend) {
                    (_, true) => ui.browser.extend(row),
                    (true, false) => ui.browser.toggle(row),
                    (false, false) => ui.browser.select(row),
                }
                // A transfer that has ended gives way to what the user does next.
                let transfer = window.global::<Transfer>();
                if transfer.get_stage() == Stage::Finished {
                    transfer.set_stage(Stage::None);
                }
                ui.show_selection(&window);
            });
        }
    });
    files.on_select_all(on(window, |ui, window| {
        ui.browser.select_all();
        ui.show_selection(window);
    }));
    files.on_clear(on(window, |ui, window| {
        ui.browser.clear();
        ui.show_selection(window);
    }));
    files.on_start_rename(on(window, |ui, window| {
        let files = window.global::<Files>();
        if let ([row], Some(cursor)) = (&ui.browser.chosen()[..], ui.browser.cursor()) {
            let name = row.name();
            // The dot of a hidden file does not start an extension.
            let stem = match name.rfind('.') {
                Some(dot) if dot > 0 && !row.folder => dot,
                _ => name.len(),
            };
            files.set_stem(stem as i32);
            files.set_renaming(cursor as i32);
        }
    }));
    let weak = window.as_weak();
    files.on_rename(move |name| {
        let Some(window) = weak.upgrade() else { return };
        window.global::<Files>().set_renaming(-1);
        with(|ui| {
            let path = match &ui.browser.chosen()[..] {
                [row] if name != row.name() => row.path.clone(),
                _ => return,
            };
            let name = name.trim().to_owned();
            ui.work(&window, "Renaming", Command::Rename { path, name });
        });
    });
    files.on_move(on(window, |ui, window| {
        let paths = ui.browser.chosen_paths();
        if !paths.is_empty() {
            ui.choose(window, Purpose::Move(paths));
        }
    }));
    files.on_remove(on(window, |ui, window| ui.ask_to_remove(window)));
    files.on_compact(on(window, |ui, window| ui.ask_to_compact(window)));
    files.on_open(on_row(window, |ui, window, row| {
        let folder = ui.browser.rows().get(row).filter(|r| r.folder);
        if let Some(path) = folder.map(|r| r.path.clone()) {
            ui.browser.open(&path);
            ui.show_files(window);
        }
    }));
    files.on_up(on(window, |ui, window| {
        ui.browser.up();
        ui.show_files(window);
    }));
    let weak = window.as_weak();
    files.on_search(move |text| {
        let Some(window) = weak.upgrade() else { return };
        with(|ui| {
            ui.browser.search(&text);
            ui.show_files(&window);
        });
    });
    files.on_add(on(window, |ui, window| ui.choose(window, Purpose::Add)));
    files.on_download(on(window, |ui, window| {
        let paths = ui.browser.chosen_paths();
        if !paths.is_empty() {
            ui.choose(window, Purpose::Save(paths));
        }
    }));
    files.on_lock(on(window, |ui, _| {
        if let Some(job) = &ui.job {
            job.cancel.cancel();
        }
        (ui.send)(Command::Lock);
    }));

    let space = window.global::<Space>();
    space.on_open(on(window, |ui, window| ui.open_storage(window)));
    space.on_close(on(window, |_, window| {
        let app = window.global::<App>();
        app.set_problem("".into());
        app.set_page(Page::Open);
    }));
    space.on_find(on(window, |ui, window| {
        ui.change_storage(window, "Looking for repositories", Command::FindSpare);
    }));
    let weak = window.as_weak();
    space.on_add(move |name| {
        let Some(window) = weak.upgrade() else { return };
        with(|ui| ui.change_storage(&window, "Adding", Command::AddRepo(name.into())));
    });
    space.on_remove(on_row(window, |ui, window, row| {
        ui.ask_to_remove_repo(window, row);
    }));
    let weak = window.as_weak();
    space.on_set_limit(move |row, text| {
        let (Some(window), Ok(row)) = (weak.upgrade(), usize::try_from(row)) else {
            return;
        };
        with(|ui| ui.set_limit(&window, row, &text));
    });
    let weak = window.as_weak();
    space.on_set_evenly(move |evenly| {
        let Some(window) = weak.upgrade() else { return };
        with(|ui| {
            let fill = match evenly {
                true => Fill::Evenly,
                false => Fill::InOrder,
            };
            let split = Split {
                fill,
                ..ui.storage.split
            };
            ui.change_storage(&window, "Saving", Command::SetSplit(split));
        });
    });
    let weak = window.as_weak();
    space.on_set_per_release(move |text| {
        let Some(window) = weak.upgrade() else { return };
        with(|ui| match whole_number(&text) {
            Some(n @ 1..=MAX_PER_RELEASE) => {
                let split = Split {
                    per_release: n,
                    ..ui.storage.split
                };
                ui.change_storage(&window, "Saving", Command::SetSplit(split));
            }
            _ => window
                .global::<App>()
                .set_problem("A release can hold from 1 to 1,000 assets.".into()),
        });
    });

    let transfer = window.global::<Transfer>();
    transfer.on_cancel(on(window, |ui, window| {
        if let Some(job) = &ui.job {
            job.cancel.cancel();
            window.global::<Transfer>().set_stopping(true);
        }
    }));
    transfer.on_dismiss(on(window, |_, window| {
        window.global::<Transfer>().set_stage(Stage::None);
    }));

    let chooser = window.global::<Local>();
    chooser.on_go(on_row(window, |ui, window, place| {
        if let Purpose::Move(_) = ui.chooser.purpose {
            ui.show_vault_folder(window, "");
        } else if let Some((_, path)) = ui.chooser.places.get(place) {
            let path = path.clone();
            ui.visit(window, path);
        }
    }));
    chooser.on_open(on_row(window, |ui, window, row| {
        if let Purpose::Move(_) = ui.chooser.purpose {
            if let Some(folder) = ui.chooser.vault_items.get(row).cloned() {
                ui.show_vault_folder(window, &folder);
            }
        } else if let Some(item) = ui.chooser.items.get(row) {
            let path = item.path.clone();
            ui.visit(window, path);
        }
    }));
    chooser.on_toggle(on_row(window, |ui, window, row| ui.toggle(window, row)));
    chooser.on_up(on(window, |ui, window| {
        if let Purpose::Move(_) = ui.chooser.purpose {
            let parent = browse::parent(&ui.chooser.vault_folder).to_owned();
            ui.show_vault_folder(window, &parent);
        } else if let Some(parent) = ui.chooser.folder.parent() {
            let parent = parent.to_owned();
            ui.visit(window, parent);
        }
    }));
    let weak = window.as_weak();
    chooser.on_create(move |name| {
        if let Some(window) = weak.upgrade() {
            with(|ui| ui.create_folder(&window, name.trim()));
        }
    });
    chooser.on_cancel(on(window, |_, window| {
        window.global::<App>().set_page(Page::Open);
    }));
    chooser.on_confirm(on(window, Ui::chosen));

    let confirm = window.global::<Confirm>();
    confirm.on_start(on(window, Ui::confirmed));
    confirm.on_cancel(on(window, |ui, window| {
        ui.scanning.cancel();
        let page = match ui.pending.take() {
            Some(Pending::RemoveRepo(..)) => Page::Storage,
            _ => Page::Open,
        };
        window.global::<App>().set_page(page);
    }));
}

impl Ui {
    /// Shows where a command led.
    pub fn show(&mut self, window: &MainWindow, view: View) {
        let app = window.global::<App>();
        app.set_problem(view.problem.unwrap_or_default().into());
        window.global::<Files>().set_working("".into());
        // Secrets stay on screen only as long as they are needed.
        app.set_recovery_key("".into());
        if !matches!(view.screen, Screen::Open { .. }) {
            self.forget(window);
        }
        let page = match view.screen {
            Screen::Busy(what) => {
                app.set_busy(what.into());
                Page::Busy
            }
            Screen::Connect => Page::Connect,
            Screen::Code { code, address } => {
                app.set_code(code.into());
                app.set_code_address(address.into());
                Page::Code
            }
            Screen::Repos { repos, access_url } => {
                app.set_access_url(access_url.into());
                app.set_repos(model(repos.into_iter().map(|r| Repo {
                    name: r.name.into(),
                    private: r.private,
                })));
                Page::Repos
            }
            Screen::NewPassphrase { repo } => {
                app.set_repo(repo.into());
                Page::NewPassphrase
            }
            Screen::RecoveryKey { repo, key } => {
                app.set_repo(repo.into());
                app.set_recovery_key(key.as_str().into());
                app.set_key_file("".into());
                Page::RecoveryKey
            }
            Screen::Unlock { repo, lost } => {
                app.set_repo(repo.into());
                app.set_lost(lost.unwrap_or_default().into());
                Page::Unlock
            }
            Screen::Open {
                repo,
                index,
                storage,
                spare,
                report,
                reveal,
                waste,
            } => {
                window
                    .global::<Files>()
                    .set_vault(browse::name(&repo).into());
                app.set_repo(repo.into());
                self.storage = storage;
                self.show_storage(window, spare);
                self.waste = waste;
                self.browser.set_index(index);
                if let Some(report) = report {
                    self.finished(window, report);
                }
                if reveal.iter().any(|p| self.browser.index().is_used(p)) {
                    self.browser.reveal(&reveal);
                }
                self.show_files(window);
                match app.get_page() {
                    Page::Storage => Page::Storage,
                    _ => Page::Open,
                }
            }
        };
        app.set_page(page);
    }

    /// Drops what was on screen from a vault that is no longer open.
    fn forget(&mut self, window: &MainWindow) {
        self.browser = Browser::default();
        self.storage = Storage::default();
        self.show_storage(window, None);
        self.pending = None;
        self.waste = None;
        self.job = None;
        self.timer.stop();
        window.global::<Transfer>().set_stage(Stage::None);
        self.show_files(window);
        if self.closing {
            let _ = slint::quit_event_loop();
        }
    }

    /// Hands over a command that only takes a moment.
    fn work(&self, window: &MainWindow, what: &str, command: Command) {
        window.global::<Files>().set_working(what.into());
        window.global::<App>().set_page(Page::Open);
        (self.send)(command);
    }

    fn show_files(&self, window: &MainWindow) {
        let files = window.global::<Files>();
        let browser = &self.browser;
        files.set_renaming(-1);
        if browser.query().is_empty() {
            files.set_query("".into());
        }
        files.set_can_go_up(!browser.folder().is_empty());
        files.set_title(match browser.folder() {
            "" => files.get_vault(),
            folder => browse::name(folder).into(),
        });
        files.set_empty(browser.index().entries().next().is_none());
        let used: u64 = self.storage.repos.iter().map(|r| r.used).sum();
        let limit: u64 = self.storage.repos.iter().map(|r| r.limit).sum();
        files.set_usage(format!("{} of {} limit", size(used), size(limit)).into());
        files.set_used(used as f32 / limit.max(1) as f32);
        files.set_waste(match self.waste {
            None => "".into(),
            Some(w) if w.frees > 0 => format!("Compacting would free {}.", size(w.frees)).into(),
            Some(w) => format!(
                "{} could be merged into {}.",
                count(w.assets, "small asset"),
                w.into
            )
            .into(),
        });
        self.show_selection(window);
    }

    fn show_selection(&self, window: &MainWindow) {
        let files = window.global::<Files>();
        let browser = &self.browser;
        let searching = !browser.query().is_empty();
        let rows = browser.rows().iter().enumerate().map(|(i, r)| {
            let place = match r.unfinished {
                Some(whole) => format!("Unfinished, {} of {} stored", size(r.size), size(whole)),
                None if searching => browse::parent(&r.path).to_owned(),
                None => String::new(),
            };
            Row {
                name: r.name().into(),
                place: place.into(),
                size: size(r.size).into(),
                date: date(r.added).into(),
                folder: r.folder,
                checked: browser.is_selected(i),
            }
        });
        update(&self.rows, rows.collect());
        files.set_cursor(browser.cursor().map_or(-1, |row| row as i32));

        let chosen = browser.chosen();
        files.set_chosen(chosen.len() as i32);
        files.set_chosen_folder(matches!(chosen[..], [row] if row.folder));
        files.set_can_download(chosen.iter().any(|r| r.unfinished.is_none()));
        files.set_chosen_name(name_of(&chosen).into());
        let bytes = size(chosen.iter().map(|r| r.size).sum());
        let assets = count(browser.chosen_assets().len(), "asset");
        files.set_chosen_info(match chosen[..] {
            [row] if row.unfinished.is_some() => {
                "This upload is unfinished. Add the same file again to carry on, or delete it to \
                 free the space."
                    .into()
            }
            [row] if !row.folder => format!("{bytes} across {assets}").into(),
            _ => {
                let files = count(chosen.iter().map(|r| r.files).sum(), "file");
                format!("{files}, {bytes} across {assets}").into()
            }
        });
        self.show_map(window);
    }

    fn show_map(&self, window: &MainWindow) {
        let arriving = self.job.as_ref().and_then(|job| job.arriving());
        let map = self.browser.map(arriving.as_deref());
        let cells: Vec<Cell> = map
            .cells
            .iter()
            .map(|c| Cell {
                fill: c.fill,
                used: c.used,
                lit: c.lit,
            })
            .collect();
        update(&self.cells, cells);
        let files = window.global::<Files>();
        let most = map.assets_per_cell * 2;
        files.set_map_scale(format!("1 cell is up to {most} GiB").into());
        let chosen = self.browser.chosen();
        let label = match chosen.len() {
            0 => format!(
                "{} in this vault",
                count(self.browser.index().assets().count(), "asset")
            ),
            _ => format!(
                "{} in {}",
                name_of(&chosen),
                count(self.browser.chosen_assets().len(), "asset")
            ),
        };
        files.set_map_label(label.into());
    }

    /// Opens the chooser.
    fn choose(&mut self, window: &MainWindow, purpose: Purpose) {
        let downloads = match purpose {
            Purpose::Save(_) => dirs::download_dir().filter(|d| d.is_dir()),
            _ => None,
        };
        self.chooser.purpose = purpose;
        if let Purpose::Move(_) = self.chooser.purpose {
            let folder = self.browser.folder().to_owned();
            return self.show_vault_folder(window, &folder);
        }
        self.chooser.places = local::places();
        let folder = downloads.or_else(dirs::home_dir).unwrap_or_default();
        self.visit(window, folder);
    }

    /// Shows the folders in a vault folder, to choose where to move things.
    pub fn show_vault_folder(&mut self, window: &MainWindow, folder: &str) {
        let Purpose::Move(moving) = &self.chooser.purpose else {
            return;
        };
        let page = window.global::<Local>();
        let vault = window.global::<Files>().get_vault();
        let folders = self.browser.folders_in(folder, moving);
        page.set_rows(model(
            folders.iter().map(|path| folder_row(browse::name(path))),
        ));
        page.set_places(model([Place {
            name: vault.clone(),
            current: folder.is_empty(),
        }]));
        page.set_message(match folders.is_empty() {
            true => "There are no folders in here.".into(),
            false => "".into(),
        });
        page.set_heading("Move to".into());
        page.set_saving(true);
        page.set_naming(false);
        page.set_title(match folder {
            "" => vault,
            _ => browse::name(folder).into(),
        });
        page.set_path(folder.into());
        page.set_can_go_up(!folder.is_empty());
        let stays = moving.iter().all(|path| browse::parent(path) == folder);
        page.set_can_confirm(!stays);
        page.set_action("Move here".into());
        let what = match &moving[..] {
            [one] => browse::name(one).to_owned(),
            many => count(many.len(), "item"),
        };
        page.set_hint(match stays {
            true => format!("Choose where to move {what}.").into(),
            false => format!("Move {what} here.").into(),
        });
        self.chooser.vault_folder = folder.to_owned();
        self.chooser.vault_items = folders;
        window.global::<App>().set_page(Page::Local);
    }

    fn create_folder(&mut self, window: &MainWindow, name: &str) {
        let page = window.global::<Local>();
        if name.contains(['/', '\\']) || check_path(name).is_err() {
            page.set_hint("That name can't be used.".into());
            return;
        }
        if let Purpose::Move(_) = self.chooser.purpose {
            let folder = match self.chooser.vault_folder.as_str() {
                "" => name.to_owned(),
                parent => format!("{parent}/{name}"),
            };
            if self
                .browser
                .index()
                .get(&folder)
                .is_some_and(|e| *e != Entry::Folder)
            {
                page.set_hint("There is already a file with that name.".into());
                return;
            }
            // It is saved along with the move, so there is nothing to undo.
            return self.show_vault_folder(window, &folder);
        }
        let folder = self.chooser.folder.join(name);
        match std::fs::create_dir(&folder) {
            Err(e) if !folder.is_dir() => {
                page.set_hint(format!("The folder could not be made: {e}").into());
            }
            _ => self.visit(window, folder),
        }
    }

    fn visit(&mut self, window: &MainWindow, folder: PathBuf) {
        self.chooser.request += 1;
        let request = self.chooser.request;
        let with_files = matches!(self.chooser.purpose, Purpose::Add);
        let path = folder.clone();
        in_background(
            window,
            move || local::list(&path, with_files),
            move |ui, window, items| {
                if ui.chooser.request == request {
                    ui.show_folder(window, &folder, items);
                }
            },
        );
    }

    /// Shows what is in a folder on this computer.
    pub fn show_folder(
        &mut self,
        window: &MainWindow,
        folder: &Path,
        items: std::io::Result<Vec<Item>>,
    ) {
        let page = window.global::<Local>();
        let saving = !matches!(self.chooser.purpose, Purpose::Add);
        page.set_heading("This computer".into());
        page.set_naming(false);
        self.chooser.folder = folder.to_owned();
        self.chooser.checked.clear();
        let message = match &items {
            Err(e) => local::list_problem(e),
            Ok(items) if items.is_empty() && saving => "There are no folders in here.".into(),
            Ok(items) if items.is_empty() => "This folder is empty.".into(),
            Ok(_) => String::new(),
        };
        let readable = items.is_ok();
        self.chooser.items = items.unwrap_or_default();
        page.set_rows(model(self.chooser.items.iter().map(|item| Row {
            name: item.name.as_str().into(),
            place: "".into(),
            size: match item.folder {
                true => "".into(),
                false => size(item.size).into(),
            },
            date: date(item.modified).into(),
            folder: item.folder,
            checked: false,
        })));
        let places = self.chooser.places.iter().map(|(name, path)| Place {
            name: name.into(),
            current: path == folder,
        });
        page.set_places(model(places));
        page.set_message(message.into());
        page.set_saving(saving);
        page.set_title(local::folder_name(folder).into());
        page.set_path(folder.display().to_string().into());
        page.set_can_go_up(folder.parent().is_some());
        page.set_can_confirm(readable && saving);
        self.show_choice(window);
        window.global::<App>().set_page(Page::Local);
    }

    fn show_choice(&self, window: &MainWindow) {
        let page = window.global::<Local>();
        if let Purpose::Save(paths) = &self.chooser.purpose {
            page.set_action("Save here".into());
            let what = match &paths[..] {
                [one] => browse::name(one).to_owned(),
                many => count(many.len(), "item"),
            };
            page.set_hint(format!("Choose where to save {what}.").into());
            return;
        }
        let chosen = self.chooser.checked.len();
        page.set_can_confirm(chosen > 0);
        page.set_hint("Tick files or whole folders. Click a folder to look inside.".into());
        page.set_action(match chosen {
            0 => "Add".into(),
            n => format!("Add {}", count(n, "item")).into(),
        });
    }

    fn toggle(&mut self, window: &MainWindow, row: usize) {
        let checked = &mut self.chooser.checked;
        let now = checked.insert(row) || !checked.remove(&row);
        let rows = window.global::<Local>().get_rows();
        if let Some(data) = rows.row_data(row) {
            rows.set_row_data(
                row,
                Row {
                    checked: now,
                    ..data
                },
            );
        }
        self.show_choice(window);
    }

    fn chosen(&mut self, window: &MainWindow) {
        let purpose = std::mem::take(&mut self.chooser.purpose);
        if let Purpose::Move(paths) = purpose {
            let folder = std::mem::take(&mut self.chooser.vault_folder);
            return self.work(window, "Moving", Command::MoveInto { paths, folder });
        }
        if let Purpose::Save(paths) = purpose {
            let bytes = local::bytes_to_download(self.browser.index(), &paths);
            let job = Arc::new(Job::download(&name_of(&self.browser.chosen()), bytes));
            (self.send)(Command::Download {
                paths,
                to: self.chooser.folder.clone(),
                job: job.clone(),
            });
            window.global::<App>().set_page(Page::Open);
            self.start(window, job);
            return;
        }
        let items = self.chooser.checked.iter();
        let picks: Vec<PathBuf> = items
            .filter_map(|i| Some(self.chooser.items.get(*i)?.path.clone()))
            .collect();
        let into = self.browser.folder().to_owned();
        let index = self.browser.index().clone();
        let cancel = Cancel::default();
        self.scanning = cancel.clone();

        let page = window.global::<Confirm>();
        page.set_scanning(true);
        page.set_danger(false);
        page.set_title("Looking through your files".into());
        page.set_info("This can take a while for large folders.".into());
        page.set_note("".into());
        page.set_warning("".into());
        page.set_action("".into());
        page.set_packs(model([]));
        window.global::<App>().set_page(Page::Confirm);
        in_background(
            window,
            move || local::plan(&picks, &into, &index, &cancel),
            |ui, window, plan| {
                // The only error is having been cancelled.
                if let Ok(plan) = plan {
                    ui.show_plan(window, plan);
                }
            },
        );
    }

    pub fn open_storage(&mut self, window: &MainWindow) {
        self.show_storage(window, None);
        let app = window.global::<App>();
        app.set_problem("".into());
        app.set_page(Page::Storage);
    }

    /// Hands over a change to the storage settings, staying on their page.
    fn change_storage(&self, window: &MainWindow, what: &str, command: Command) {
        window.global::<App>().set_problem("".into());
        window.global::<Files>().set_working(what.into());
        (self.send)(command);
    }

    fn set_limit(&self, window: &MainWindow, row: usize, text: &str) {
        let Some(repo) = self.storage.repos.get(row) else {
            return;
        };
        match whole_number(text).map(|gib| u64::from(gib) << 30) {
            Some(limit) if limit <= MAX_LIMIT => {
                let repo = repo.id;
                self.change_storage(window, "Saving", Command::SetLimit { repo, limit });
            }
            _ => window
                .global::<App>()
                .set_problem("A limit can be from 0 to 2,048 GiB, which is 2 TiB.".into()),
        }
    }

    pub fn ask_to_remove_repo(&mut self, window: &MainWindow, row: usize) {
        let Some(repo) = self.storage.repos.get(row) else {
            return;
        };
        let (id, name, used) = (repo.id, repo.name.clone(), repo.used);
        let question = Question {
            title: format!("Remove {name}?"),
            info: match used {
                0 => "Nothing is stored in it.".into(),
                _ => format!(
                    "Its files, {}, are downloaded and stored again in your other repositories.",
                    size(used)
                ),
            },
            note: "Nothing is deleted from it until it is safely stored elsewhere. The repository \
                   itself stays on GitHub, and you can delete it there afterwards."
                .into(),
            action: "Remove",
        };
        self.ask(window, &question, Pending::RemoveRepo(id, name, used));
    }

    fn show_storage(&self, window: &MainWindow, spare: Option<Vec<String>>) {
        let stores = self.storage.repos.iter().map(|repo| Store {
            name: repo.name.as_str().into(),
            info: match repo.reachable {
                true => {
                    format!("{} in {}", size(repo.used), count(repo.releases, "release")).into()
                }
                false => "Can't be reached. Files in it are unavailable.".into(),
            },
            used: repo.used as f32 / repo.limit.max(1) as f32,
            limit: (repo.limit >> 30).to_string().into(),
            away: !repo.reachable,
        });
        update(&self.stores, stores.collect());
        let space = window.global::<Space>();
        space.set_per_release(self.storage.split.per_release.to_string().into());
        space.set_evenly(self.storage.split.fill == Fill::Evenly);
        space.set_searched(spare.is_some());
        let spare = spare.unwrap_or_default();
        space.set_spare(model(spare.into_iter().map(SharedString::from)));
    }

    /// The limit to raise, and what to, if a plan does not fit at present.
    fn limit_for(&self, plan: &Plan) -> Option<(u64, u64)> {
        self.storage
            .raise_for(&plan.batch.stored_sizes(), LIMIT_STEP)
    }

    fn fits(&self, plan: &Plan) -> bool {
        self.storage.fits(&plan.batch.stored_sizes())
    }

    /// Asks whether to go ahead with an upload.
    pub fn show_plan(&mut self, window: &MainWindow, plan: Plan) {
        let page = window.global::<Confirm>();
        page.set_scanning(false);
        page.set_danger(false);
        let (files, assets) = (plan.batch.file_count(), plan.batch.asset_count());
        let mut notes = Vec::new();
        if plan.already > 0 {
            notes.push(match plan.already {
                1 => "1 file is already in the vault and will be left out.".to_owned(),
                n => format!("{n} files are already in the vault and will be left out."),
            });
        }
        if plan.resumed > 0 {
            let files = count(plan.resumed, "unfinished file");
            notes.push(format!(
                "{files} will carry on from where the upload stopped."
            ));
        }
        notes.push(describe(&plan.skipped));
        if plan.is_empty() {
            page.set_title("Nothing new to add".into());
            page.set_info("".into());
            page.set_action("".into());
        } else {
            page.set_title(format!("Add {}", plan.name).into());
            let stored = match assets {
                0 => "There is nothing in them to upload.".to_owned(),
                1 => "Encrypted here, then stored as 1 new asset.".to_owned(),
                n => format!("Encrypted here, then stored as {n} new assets."),
            };
            let summary = format!(
                "{}, {}. {stored}",
                count(files, "file"),
                size(plan.batch.total())
            );
            page.set_info(summary.into());
            page.set_action("Encrypt and upload".into());
            notes.push(
                "Keep another copy of anything you can't replace. GitHub can limit or suspend \
                 accounts for excessive use."
                    .to_owned(),
            );
        }
        page.set_warning(match self.limit_for(&plan) {
            _ if plan.is_empty() || self.fits(&plan) => "".into(),
            Some((id, limit)) => {
                page.set_action(format!("Raise limit to {} and upload", size(limit)).into());
                let repo = self.storage.repos.iter().find(|r| r.id == id);
                let (name, now) = repo.map_or(("", 0), |r| (r.name.as_str(), r.limit));
                format!("This goes past the {} limit of {name}.", size(now)).into()
            }
            None => {
                page.set_action("".into());
                "Your repositories don't have room for this. Add one or raise a limit in Storage, \
                 then add these files again."
                    .into()
            }
        });
        notes.retain(|n| !n.is_empty());
        page.set_note(notes.join("\n\n").into());
        let last = plan.batch.total() % MAX_DATA;
        let fill = |n: usize| match n + 1 == assets && last > 0 {
            true => last as f32 / MAX_DATA as f32,
            false => 1.0,
        };
        let shown = assets.saturating_sub(MAX_PACKS)..assets;
        page.set_packs(model(shown.map(fill)));
        self.pending = Some(Pending::Upload(plan));
        window.global::<App>().set_page(Page::Confirm);
    }

    /// Fills in the page that asks whether to go ahead.
    fn ask(&mut self, window: &MainWindow, question: &Question, pending: Pending) {
        let page = window.global::<Confirm>();
        page.set_scanning(false);
        page.set_danger(matches!(
            pending,
            Pending::Remove(_) | Pending::RemoveRepo(..)
        ));
        page.set_packs(model([]));
        page.set_warning("".into());
        page.set_title(question.title.as_str().into());
        page.set_info(question.info.as_str().into());
        page.set_note(question.note.as_str().into());
        page.set_action(question.action.into());
        self.pending = Some(pending);
        window.global::<App>().set_page(Page::Confirm);
    }

    pub fn ask_to_remove(&mut self, window: &MainWindow) {
        let chosen = self.browser.chosen();
        if chosen.is_empty() {
            return;
        }
        let files = chosen.iter().map(|r| r.files).sum();
        let bytes = size(chosen.iter().map(|r| r.size).sum());
        let note = match self.browser.freed_by_removing() {
            (_, 0) => String::new(),
            (now, later) => format!(
                "{} on GitHub is freed now. The other {} shares assets with files you are \
                 keeping, and compacting the vault frees it.",
                size(now),
                size(later)
            ),
        };
        let question = Question {
            title: format!("Delete {}?", name_of(&chosen)),
            info: format!("{}, {bytes}. This can't be undone.", count(files, "file")),
            note,
            action: "Delete",
        };
        let paths = self.browser.chosen_paths();
        self.ask(window, &question, Pending::Remove(paths));
    }

    pub fn ask_to_compact(&mut self, window: &MainWindow) {
        let Some(waste) = self.waste else { return };
        let assets = count(waste.assets, "asset");
        let info = match waste.into {
            0 => format!("{assets} with nothing in use will be deleted."),
            n => format!("{assets} will be packed into {n}."),
        };
        let frees = match waste.frees {
            0 => String::new(),
            bytes => format!(" This frees {}.", size(bytes)),
        };
        let question = Question {
            title: "Compact vault?".into(),
            info: info + &frees,
            note: match waste.moves {
                0 => "Nothing has to be downloaded.".into(),
                bytes => format!(
                    "This downloads {0} and uploads it again. Nothing is deleted until its \
                     contents are safely stored in a new asset.",
                    size(bytes)
                ),
            },
            action: "Compact",
        };
        self.ask(window, &question, Pending::Compact(waste));
    }

    fn confirmed(&mut self, window: &MainWindow) {
        let job = match self.pending.take() {
            None => return,
            Some(Pending::Remove(paths)) => {
                self.browser.clear();
                self.show_selection(window);
                return self.work(window, "Deleting", Command::Remove(paths));
            }
            Some(Pending::Compact(waste)) => {
                let job = Arc::new(Job::compact(waste.moves));
                (self.send)(Command::Compact(job.clone()));
                job
            }
            Some(Pending::RemoveRepo(id, name, used)) => {
                let job = Arc::new(Job::empty(&name, used));
                (self.send)(Command::RemoveRepo(id, job.clone()));
                job
            }
            Some(Pending::Upload(plan)) => {
                if !self.fits(&plan)
                    && let Some((repo, limit)) = self.limit_for(&plan)
                {
                    (self.send)(Command::SetLimit { repo, limit });
                }
                let job = Arc::new(Job::upload(&plan.name, &plan.batch));
                (self.send)(Command::Upload(plan, job.clone()));
                job
            }
        };
        window.global::<App>().set_page(Page::Open);
        self.start(window, job);
    }

    /// Shows a transfer that has been handed over.
    pub fn start(&mut self, window: &MainWindow, job: Arc<Job>) {
        let transfer = window.global::<Transfer>();
        transfer.set_title(job.title().into());
        transfer.set_note(job.note().into());
        transfer.set_stopping(false);
        transfer.set_stage(Stage::Running);
        self.job = Some(job);
        self.meter = Meter::default();
        self.tick(window);
        let weak = window.as_weak();
        self.timer.start(slint::TimerMode::Repeated, TICK, move || {
            if let Some(window) = weak.upgrade() {
                with(|ui| ui.tick(&window));
            }
        });
    }

    fn tick(&mut self, window: &MainWindow) {
        let Some(job) = self.job.clone() else { return };
        let transfer = window.global::<Transfer>();
        let done = job.done();
        transfer.set_done(done as f32);
        transfer.set_percent(format!("{}%", (done * 100.0) as u32).into());
        let speed = self.meter.speed(Instant::now(), job.progress.sent());
        let pace = match speed {
            _ if job.left() == 0 => "Finishing up".to_owned(),
            None => "Starting".to_owned(),
            Some(0) => "Waiting for GitHub".to_owned(),
            Some(speed) => {
                let left = time_left(job.left(), speed).unwrap_or_default();
                format!("{}/s, {left}", size(speed))
            }
        };
        let moved = (job.size as f64 * done) as u64;
        transfer.set_info(format!("{} of {}\n{pace}", size(moved), size(job.size)).into());
        if job.arriving().is_some() {
            self.show_map(window);
        }
    }

    fn finished(&mut self, window: &MainWindow, report: Report) {
        self.timer.stop();
        self.job = None;
        if self.closing {
            let _ = slint::quit_event_loop();
        }
        let transfer = window.global::<Transfer>();
        transfer.set_stopping(false);
        transfer.set_stage(Stage::Finished);
        transfer.set_title(report.title.into());
        transfer.set_info(report.note.into());
        transfer.set_note(describe(&report.failures).into());
    }
}

/// What to ask before doing something.
struct Question {
    title: String,
    info: String,
    note: String,
    action: &'static str,
}

/// The selection in a few words.
fn name_of(rows: &[&browse::Row]) -> String {
    match rows {
        [one] => one.name().to_owned(),
        many => count(many.len(), "item"),
    }
}

fn folder_row(name: &str) -> Row {
    Row {
        name: name.into(),
        folder: true,
        ..Row::default()
    }
}

/// Reads a number that may have commas in it.
fn whole_number(text: &str) -> Option<u32> {
    text.trim().replace(',', "").parse().ok()
}

fn count(n: usize, thing: &str) -> String {
    match n {
        1 => format!("1 {thing}"),
        n => format!("{n} {thing}s"),
    }
}

/// A day in the local time zone, such as `Mar 4, 2026`.
fn date(nanos: i64) -> String {
    if nanos == i64::MIN {
        return String::new();
    }
    let time = Timestamp::from_nanosecond(nanos.into()).unwrap_or_default();
    let local = time.to_zoned_datetime(TimeZone::system());
    local.strftime("%b %-d, %Y").to_string()
}

/// A size as people write it, such as `1.4 GiB`.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return count(bytes as usize, "byte");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    // 1023.95 and up would be shown as 1024.0.
    while value >= 1023.95 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let digits = usize::from(value.fract() >= 0.05 && value.fract() < 0.95);
    format!("{value:.digits$} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_naturally() {
        let gib = 1u64 << 30;
        for (bytes, text) in [
            (0, "0 bytes"),
            (1, "1 byte"),
            (1023, "1023 bytes"),
            (1024, "1 KiB"),
            (gib - 1, "1 GiB"),
            (gib * 3 / 2, "1.5 GiB"),
            (500 * gib, "500 GiB"),
        ] {
            assert_eq!(size(bytes), text);
        }
    }
}
