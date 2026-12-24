//! Draws every screen to PNG files without opening a window.
//!
//! `cargo run -p vault-app --example screenshots -- some/folder`

use std::{path::Path, rc::Rc};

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
    passphrase,
    ui::{App, MainWindow},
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
    let app = window.global::<App>();
    app.set_install_url(vault_core::github::INSTALL_URL.into());
    app.on_strength(|text| passphrase::strength(&text));
    window.show().expect("a visible window");

    let repo = || "ada/my-vault".to_owned();
    let choice = |name: &str, private| RepoChoice {
        name: name.into(),
        private,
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
        ("repos-none", Screen::Repos(vec![]), None),
        (
            "repos",
            Screen::Repos(vec![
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
            Screen::Unlock { repo: repo() },
            Some("That is not the right key for this vault."),
        ),
        ("busy", Screen::Busy("Unlocking"), None),
        (
            "open",
            Screen::Open {
                repo: repo(),
                files: 12,
                bytes: 170_000_000_000,
            },
            None,
        ),
    ];
    for (theme, scheme) in [("dark", ColorScheme::Dark), ("light", ColorScheme::Light)] {
        window.set_color_scheme(scheme);
        for (size, width, height) in [("", 1280, 800), ("-small", 640, 720)] {
            surface.set_size(PhysicalSize::new(width, height));
            for (name, screen, problem) in &screens {
                window.show_view(&View {
                    screen: screen.clone(),
                    problem: problem.map(str::to_owned),
                });
                slint::platform::update_timers_and_animations();
                save(
                    &window,
                    &Path::new(&folder).join(format!("{name}-{theme}{size}.png")),
                );
            }
        }
    }
}
