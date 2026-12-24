//! Puts a [`View`] on screen.

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{
    flow::{Screen, View},
    ui::{App, MainWindow, Page, Repo},
};

impl MainWindow {
    pub fn show_view(&self, view: &View) {
        let app = self.global::<App>();
        app.set_problem(view.problem.as_deref().unwrap_or_default().into());
        // Secrets stay on screen only as long as they are needed.
        app.set_recovery_key("".into());
        let page = match &view.screen {
            Screen::Busy(what) => {
                app.set_busy((*what).into());
                Page::Busy
            }
            Screen::Connect => Page::Connect,
            Screen::Code { code, address } => {
                app.set_code(code.into());
                app.set_code_address(address.into());
                Page::Code
            }
            Screen::Repos(repos) => {
                let repos = repos.iter().map(|r| Repo {
                    name: r.name.clone().into(),
                    private: r.private,
                });
                let repos: VecModel<Repo> = repos.collect();
                app.set_repos(ModelRc::new(repos));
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
            Screen::Open { repo, files, bytes } => {
                app.set_repo(repo.into());
                app.set_summary(summary(*files, *bytes).into());
                Page::Open
            }
        };
        app.set_page(page);
    }
}

fn summary(files: usize, bytes: u64) -> String {
    let files = match files {
        0 => return "Nothing stored yet".into(),
        1 => "1 file".to_owned(),
        n => format!("{n} files"),
    };
    format!("{files}, {}", size(bytes))
}

/// A size as people write it, such as `1.4 GiB`.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    // 1023.95 and up would be shown as 1024.0.
    while value >= 1023.95 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_naturally() {
        let gib = 1u64 << 30;
        for (bytes, text) in [
            (0, "0 bytes"),
            (1023, "1023 bytes"),
            (1024, "1.0 KiB"),
            (gib - 1, "1.0 GiB"),
            (gib * 3 / 2, "1.5 GiB"),
        ] {
            assert_eq!(size(bytes), text);
        }
        assert_eq!(summary(0, 0), "Nothing stored yet");
        assert_eq!(summary(1, 2048), "1 file, 2.0 KiB");
    }
}
