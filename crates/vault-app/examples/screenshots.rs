//! Draws every screen to PNG files without opening a window.
//!
//! `cargo run -p vault-app --example screenshots -- some/folder`

use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use slint::{
    ComponentHandle, PhysicalSize,
    language::ColorScheme,
    platform::{
        Platform, PlatformError, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use vault_app::{
    flow::{RepoChoice, Screen, View},
    local::{Item, plan},
    transfer::{Job, Report},
    ui::{Files, Local, MainWindow},
    window::{self, Ui},
};
use vault_core::{
    github::pace::Cancel,
    index::{Change, Entry, Extent, File, Index, Partial, Piece},
    layout::MAX_DATA,
    object::ObjectId,
    storage::{RepoSpace, Split, Storage},
};

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn save(window: &MainWindow, path: &Path) {
    let image = window
        .window()
        .take_snapshot()
        .expect("a picture of the window");
    let file = std::fs::File::create(path).expect("a new file");
    let mut encoder = png::Encoder::new(file, image.width(), image.height());
    encoder.set_color(png::ColorType::Rgba);
    let mut writer = encoder.write_header().expect("a PNG header");
    writer.write_image_data(image.as_bytes()).expect("PNG data");
}

fn main() {
    let folder = std::env::args().nth(1).expect("usage: screenshots folder");
    let surface = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(surface.clone()))).expect("first platform");
    let window = MainWindow::new().expect("a window");
    window::attach(&window, |_| {});
    window.show().expect("a visible window");

    let repo = || "ada/my-vault".to_owned();
    let choice = |name: &str, private| RepoChoice {
        name: name.into(),
        private,
    };
    let repos = |repos| Screen::Repos {
        repos,
        access_url: vault_core::github::INSTALL_URL.into(),
    };
    let index = Arc::new(sample());
    let space = |id, name: &str, used: u64, limit: u64, reachable| RepoSpace {
        id,
        name: name.into(),
        limit: limit << 30,
        used: used << 30,
        releases: 1,
        reachable,
    };
    let open = |index: &Arc<Index>, report| Screen::Open {
        repo: repo(),
        index: index.clone(),
        storage: Storage {
            repos: vec![
                space(0, "ada/my-vault", 500, 500, true),
                space(1, "ada/my-vault-2", 212, 2048, true),
                space(2, "ada/old-laptop", 0, 500, false),
            ],
            split: Split::default(),
        },
        spare: None,
        report,
        reveal: vec![],
        waste: Some(vault_core::compact::Waste {
            assets: 6,
            into: 2,
            moves: 3 << 30,
            frees: 1_300_000_000,
        }),
    };
    let screens = [
        ("connect", Screen::Connect, None),
        (
            "code",
            Screen::Code {
                code: "ABCD-1234".into(),
                address: "https://github.com/login/device".into(),
            },
            None,
        ),
        ("repos-none", repos(vec![]), None),
        (
            "repos",
            repos(vec![
                choice("ada/my-vault", true),
                choice("ada/website", false),
                choice("ada/thesis", true),
            ]),
            None,
        ),
        ("passphrase", Screen::NewPassphrase { repo: repo() }, None),
        (
            "recovery-key",
            Screen::RecoveryKey {
                repo: repo(),
                key: vault_core::keys::RecoveryKey::from_bytes([0x5a; 32]).to_text(),
            },
            None,
        ),
        (
            "unlock",
            Screen::Unlock {
                repo: repo(),
                lost: None,
            },
            Some("That is not the right key for this vault."),
        ),
        (
            "restore",
            Screen::Unlock {
                repo: "ada/my-vault-2".into(),
                lost: Some(repo()),
            },
            None,
        ),
        ("busy", Screen::Busy("Unlocking"), None),
        ("empty", open(&Arc::default(), None), None),
        ("open", open(&index, None), None),
        (
            "finished",
            open(
                &index,
                Some(Report {
                    title: "Stopped early".into(),
                    note: "GitHub cannot be reached. Files that finished are in the vault.".into(),
                    failures: vec![vault_core::batch::Failure {
                        path: "/home/ada/Trip/lock".into(),
                        reason: "links are not stored".into(),
                    }],
                    complete: false,
                }),
            ),
            None,
        ),
    ];
    for (theme, scheme) in [("dark", ColorScheme::Dark), ("light", ColorScheme::Light)] {
        window.set_color_scheme(scheme);
        for (size, width, height) in [("", 1280, 800), ("-small", 640, 720)] {
            surface.set_size(PhysicalSize::new(width, height));
            let draw = |name: &str| {
                slint::platform::update_timers_and_animations();
                let path = Path::new(&folder).join(format!("{name}-{theme}{size}.png"));
                save(&window, &path);
            };
            for (name, screen, problem) in &screens {
                window::with(|ui| {
                    ui.show(
                        &window,
                        View {
                            screen: screen.clone(),
                            problem: problem.map(str::to_owned),
                        },
                    );
                });
                draw(name);
            }
            window::with(|ui| {
                let screen = open(&index, None);
                ui.show(
                    &window,
                    View {
                        screen,
                        problem: None,
                    },
                );
            });
            let files = window.global::<Files>();
            files.invoke_select(7, false, false);
            files.invoke_clear();
            draw("waste");
            files.invoke_select(7, false, false);
            draw("selected");
            files.invoke_start_rename();
            draw("renaming");
            files.set_renaming(-1);
            files.invoke_select(4, false, true);
            draw("several");
            files.invoke_move();
            draw("move");
            window.global::<Local>().set_naming(true);
            draw("new-folder");
            files.invoke_remove();
            draw("remove");
            files.invoke_compact();
            draw("compact");
            files.invoke_clear();
            let with_ui = |name: &str, act: &dyn Fn(&mut Ui)| {
                window::with(|ui| act(ui));
                draw(name);
            };
            with_ui("choose", &|ui| {
                ui.show_folder(&window, Path::new("/home/ada/Pictures"), Ok(local_items()));
            });
            let picks = [PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")];
            let ready = || plan(&picks, "", &index, &Cancel::default()).expect("a plan");
            with_ui("confirm", &|ui| ui.show_plan(&window, ready()));
            window::with(|ui| {
                let screen = open(&index, None);
                ui.show(
                    &window,
                    View {
                        screen,
                        problem: None,
                    },
                );
            });
            with_ui("storage", &|ui| ui.open_storage(&window));
            let mut screen = open(&index, None);
            if let Screen::Open { spare, .. } = &mut screen {
                *spare = Some(vec!["ada/photos".into()]);
            }
            let problem = Some("A limit can be from 0 to 2,048 GiB, which is 2 TiB.".into());
            window::with(|ui| ui.show(&window, View { screen, problem }));
            draw("storage-add");
            // The whole page, without scrolling.
            surface.set_size(PhysicalSize::new(width, 1500));
            draw("storage-tall");
            surface.set_size(PhysicalSize::new(width, height));
            with_ui("storage-remove", &|ui| ui.ask_to_remove_repo(&window, 1));
            window
                .global::<vault_app::ui::App>()
                .set_page(vault_app::ui::Page::Open);
            with_ui("uploading", &|ui| {
                ui.start(&window, Arc::new(Job::upload("ui", &ready().batch)));
            });
        }
    }
}

/// A vault like the one in the mockup.
fn sample() -> Index {
    let mut index = Index::default();
    let mut number = 0;
    for (day, (path, gib)) in [
        ("Film scans/1987.tar", 61.4),
        ("Wedding footage/raw.mov", 38.2),
        ("Studio sessions/all.wav", 29.0),
        ("Old laptop backup.tar", 19.6),
        ("Tax records/2025.zip", 0.4),
        ("Map tiles.mbtiles", 7.4),
        ("Notes export.zip", 0.6),
        ("Harbour panorama.tif", 0.8),
        ("Sketchbook.pdf", 0.3),
        ("Interview audio/one.flac", 0.9),
    ]
    .into_iter()
    .enumerate()
    {
        let size = (gib * f64::from(1 << 30)) as u64;
        let mut extents = Vec::new();
        let mut left = size;
        while left > 0 {
            number += 1;
            let len = left.min(MAX_DATA);
            let id = ObjectId::parse(&format!("{number:032x}")).expect("an id");
            index.apply(&Change::AddAsset { id, len }).expect("room");
            extents.push(Extent {
                asset: id,
                offset: 0,
                len,
            });
            left -= len;
        }
        let entry = Entry::File(File {
            size,
            modified: 0,
            added: 1_772_600_000_000_000_000 + day as i64 * 2_600_000_000_000_000,
            extents,
        });
        let path = path.to_owned();
        index.apply(&Change::Put { path, entry }).expect("room");
    }
    // The last asset of an upload that stopped has not arrived.
    let id = ObjectId::parse(&format!("{:032x}", 9999)).expect("an id");
    let len = MAX_DATA;
    index.apply(&Change::AddAsset { id, len }).expect("room");
    let extent = Extent {
        asset: id,
        offset: 0,
        len,
    };
    let entry = Entry::Partial(Partial {
        size: 3 * MAX_DATA / 2,
        modified: 0,
        added: 1_798_000_000_000_000_000,
        pieces: vec![Piece { start: 0, extent }],
    });
    let path = "Garden timelapse.mp4".to_owned();
    index.apply(&Change::Put { path, entry }).expect("room");
    index
}

fn local_items() -> Vec<Item> {
    let item = |name: &str, folder, size| Item {
        name: name.into(),
        path: Path::new("/home/ada/Pictures").join(name),
        folder,
        size,
        modified: 1_780_000_000_000_000_000,
    };
    vec![
        item("Camera", true, 0),
        item("Lisbon trip", true, 0),
        item("harbour.tif", false, 812_000_000),
        item("portrait.jpg", false, 4_200_000),
    ]
}
