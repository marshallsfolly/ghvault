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
use vault_core::{github::pace::Cancel, layout::MAX_DATA};
use zeroize::Zeroizing;

use crate::{
    browse::{self, Browser},
    flow::{Command, Screen, View, describe},
    local::{self, Item, Plan},
    passphrase,
    storage::save_recovery_key,
    transfer::{Job, Meter, Report, time_left},
    ui::{App, Cell, Confirm, Files, Local, MainWindow, Page, Place, Repo, Row, Stage, Transfer},
};

/// How often the progress of a transfer is redrawn.
const TICK: Duration = Duration::from_millis(250);
/// Limits are raised to a multiple of this.
const LIMIT_STEP: u64 = 250 << 30;
/// Squares drawn when confirming an upload.
const MAX_PACKS: usize = 10;

/// Choosing something on this computer.
#[derive(Default)]
struct Chooser {
    folder: PathBuf,
    places: Vec<(String, PathBuf)>,
    items: Vec<Item>,
    checked: BTreeSet<usize>,
    /// The vault path to save, or `None` when adding files.
    saving: Option<String>,
    /// Which folder was asked for last, to ignore replies that come late.
    request: u32,
}

pub struct Ui {
    send: Box<dyn Fn(Command)>,
    browser: Browser,
    limit: u64,
    cells: Rc<VecModel<Cell>>,
    job: Option<Arc<Job>>,
    meter: Meter,
    timer: Timer,
    chooser: Chooser,
    plan: Option<Plan>,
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

/// Sets up the window. Slow commands go to `send`.
pub fn attach(window: &MainWindow, send: impl Fn(Command) + 'static) {
    let cells = Rc::new(VecModel::default());
    window
        .global::<Files>()
        .set_cells(ModelRc::from(cells.clone()));
    UI.set(Some(Ui {
        send: Box::new(send),
        browser: Browser::default(),
        limit: 0,
        cells,
        job: None,
        meter: Meter::default(),
        timer: Timer::default(),
        chooser: Chooser::default(),
        plan: None,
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
    files.on_select(on_row(window, |ui, window, row| {
        ui.browser.select(row);
        // A transfer that has ended gives way to what the user does next.
        let transfer = window.global::<Transfer>();
        if transfer.get_stage() == Stage::Finished {
            transfer.set_stage(Stage::None);
        }
        ui.show_selection(window);
    }));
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
    files.on_add(on(window, |ui, window| ui.choose(window, None)));
    files.on_download(on(window, |ui, window| {
        let path = ui.browser.selection().map(|r| r.path.clone());
        if path.is_some() {
            ui.choose(window, path);
        }
    }));
    files.on_lock(on(window, |ui, _| {
        if let Some(job) = &ui.job {
            job.cancel.cancel();
        }
        (ui.send)(Command::Lock);
    }));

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
        if let Some((_, path)) = ui.chooser.places.get(place) {
            let path = path.clone();
            ui.visit(window, path);
        }
    }));
    chooser.on_open(on_row(window, |ui, window, row| {
        if let Some(item) = ui.chooser.items.get(row) {
            let path = item.path.clone();
            ui.visit(window, path);
        }
    }));
    chooser.on_toggle(on_row(window, |ui, window, row| ui.toggle(window, row)));
    chooser.on_up(on(window, |ui, window| {
        if let Some(parent) = ui.chooser.folder.parent() {
            let parent = parent.to_owned();
            ui.visit(window, parent);
        }
    }));
    chooser.on_cancel(on(window, |_, window| {
        window.global::<App>().set_page(Page::Open);
    }));
    chooser.on_confirm(on(window, Ui::chosen));

    let confirm = window.global::<Confirm>();
    confirm.on_start(on(window, Ui::start_upload));
    confirm.on_cancel(on(window, |ui, window| {
        ui.scanning.cancel();
        ui.plan = None;
        window.global::<App>().set_page(Page::Open);
    }));
}

impl Ui {
    /// Shows where a command led.
    pub fn show(&mut self, window: &MainWindow, view: View) {
        let app = window.global::<App>();
        app.set_problem(view.problem.unwrap_or_default().into());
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
            Screen::Unlock { repo } => {
                app.set_repo(repo.into());
                Page::Unlock
            }
            Screen::Open {
                repo,
                index,
                limit,
                report,
            } => {
                window
                    .global::<Files>()
                    .set_vault(browse::name(&repo).into());
                app.set_repo(repo.into());
                self.limit = limit;
                self.browser.set_index(index);
                if let Some(report) = report {
                    self.finished(window, report);
                }
                self.show_files(window);
                Page::Open
            }
        };
        app.set_page(page);
    }

    /// Drops what was on screen from a vault that is no longer open.
    fn forget(&mut self, window: &MainWindow) {
        self.browser = Browser::default();
        self.plan = None;
        self.job = None;
        self.timer.stop();
        window.global::<Transfer>().set_stage(Stage::None);
        self.show_files(window);
        if self.closing {
            let _ = slint::quit_event_loop();
        }
    }

    fn show_files(&self, window: &MainWindow) {
        let files = window.global::<Files>();
        let browser = &self.browser;
        let searching = !browser.query().is_empty();
        files.set_rows(model(browser.rows().iter().map(|r| {
            let place = r.path.rsplit_once('/').map_or("", |(place, _)| place);
            Row {
                name: r.name().into(),
                place: if searching { place.into() } else { "".into() },
                size: size(r.size).into(),
                date: date(r.added).into(),
                folder: r.folder,
                checked: false,
            }
        })));
        if !searching {
            files.set_query("".into());
        }
        files.set_can_go_up(!browser.folder().is_empty());
        files.set_title(match browser.folder() {
            "" => files.get_vault(),
            folder => browse::name(folder).into(),
        });
        files.set_empty(browser.index().entries().next().is_none());
        let stored = browser.stored();
        files.set_usage(format!("{} of {} limit", size(stored), size(self.limit)).into());
        files.set_used(stored as f32 / self.limit.max(1) as f32);
        self.show_selection(window);
    }

    fn show_selection(&self, window: &MainWindow) {
        let files = window.global::<Files>();
        let browser = &self.browser;
        files.set_selected(browser.selected().map_or(-1, |row| row as i32));
        if let Some(row) = browser.selection() {
            let assets = count(browser.assets_of(&row.path).len(), "asset");
            let inside = match row.folder {
                true => format!("{}, ", count(row.files, "file")),
                false => String::new(),
            };
            files.set_chosen_name(row.name().into());
            files.set_chosen_info(format!("{inside}{} across {assets}", size(row.size)).into());
            files.set_chosen_folder(row.folder);
        }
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
        // Only cells that changed are drawn again.
        if cells.len() == self.cells.row_count() {
            for (i, cell) in cells.into_iter().enumerate() {
                if self.cells.row_data(i).as_ref() != Some(&cell) {
                    self.cells.set_row_data(i, cell);
                }
            }
        } else {
            self.cells.set_vec(cells);
        }
        let files = window.global::<Files>();
        let most = map.assets_per_cell * 2;
        files.set_map_scale(format!("1 cell is up to {most} GiB").into());
        let label = match self.browser.selection() {
            Some(row) => format!(
                "{} is in {}",
                row.name(),
                count(self.browser.assets_of(&row.path).len(), "asset")
            ),
            None => format!(
                "{} in this vault",
                count(self.browser.index().assets().count(), "asset")
            ),
        };
        files.set_map_label(label.into());
    }

    /// Opens the chooser, to save `saving` or else to add files.
    fn choose(&mut self, window: &MainWindow, saving: Option<String>) {
        let folder = match &saving {
            Some(_) => dirs::download_dir().filter(|d| d.is_dir()),
            None => None,
        };
        self.chooser.saving = saving;
        self.chooser.places = local::places();
        let folder = folder.or_else(dirs::home_dir).unwrap_or_default();
        self.visit(window, folder);
    }

    fn visit(&mut self, window: &MainWindow, folder: PathBuf) {
        self.chooser.request += 1;
        let request = self.chooser.request;
        let with_files = self.chooser.saving.is_none();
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
        let saving = self.chooser.saving.is_some();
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
        if let Some(path) = &self.chooser.saving {
            page.set_action("Save here".into());
            page.set_hint(format!("Choose where to save {}.", browse::name(path)).into());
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
        if let Some(path) = self.chooser.saving.take() {
            let bytes = self.browser.selection().map_or(0, |r| r.size);
            let job = Arc::new(Job::download(browse::name(&path), bytes));
            (self.send)(Command::Download {
                path,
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

    /// The limit to ask for if a plan does not fit under the present one.
    fn limit_for(&self, plan: &Plan) -> Option<u64> {
        let total = self.browser.stored() + plan.batch.total();
        (total > self.limit).then(|| total.next_multiple_of(LIMIT_STEP))
    }

    /// Asks whether to go ahead with an upload.
    pub fn show_plan(&mut self, window: &MainWindow, plan: Plan) {
        let page = window.global::<Confirm>();
        page.set_scanning(false);
        let (files, assets) = (plan.batch.file_count(), plan.batch.asset_count());
        let mut notes = Vec::new();
        if plan.already > 0 {
            notes.push(match plan.already {
                1 => "1 file is already in the vault and will be left out.".to_owned(),
                n => format!("{n} files are already in the vault and will be left out."),
            });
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
            Some(limit) if !plan.is_empty() => {
                page.set_action(format!("Raise limit to {} and upload", size(limit)).into());
                format!("This goes past your {} limit.", size(self.limit)).into()
            }
            _ => "".into(),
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
        self.plan = Some(plan);
        window.global::<App>().set_page(Page::Confirm);
    }

    fn start_upload(&mut self, window: &MainWindow) {
        let Some(plan) = self.plan.take() else { return };
        if let Some(limit) = self.limit_for(&plan) {
            (self.send)(Command::SetLimit(limit));
        }
        let job = Arc::new(Job::upload(&plan.name, &plan.batch));
        (self.send)(Command::Upload(plan, job.clone()));
        window.global::<App>().set_page(Page::Open);
        self.start(window, job);
    }

    /// Shows a transfer that has been handed over.
    pub fn start(&mut self, window: &MainWindow, job: Arc<Job>) {
        let transfer = window.global::<Transfer>();
        let doing = match job.is_upload() {
            true => "Uploading",
            false => "Downloading",
        };
        transfer.set_title(format!("{doing} {}", job.name).into());
        transfer.set_note(match job.is_upload() {
            true => "If the connection drops, finished assets are kept and only the current \
                     ones restart."
                .into(),
            false => "".into(),
        });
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
        if job.is_upload() {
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
        if let Some(path) = report.reveal.filter(|p| self.browser.index().is_used(p)) {
            self.browser.reveal(&path);
        }
    }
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
