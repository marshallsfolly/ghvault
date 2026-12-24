#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

use slint::{ComponentHandle, Weak};
use vault_app::{
    flow::{Command, Flow},
    storage::Folders,
    ui::MainWindow,
    window,
};
use vault_core::{github::client::Client, login::LoginFile};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let folders = Folders::standard().ok_or("this account has no home folder")?;
    let window = MainWindow::new()?;
    // Lets Linux desktops tell whose window it is. Fails without a window.
    slint::set_xdg_app_id("ghvault")?;
    let (commands, inbox) = mpsc::channel();
    commands.send(Command::Start)?;

    // Checks come on a timer, so they must not pile up while GitHub is slow.
    let checking = Arc::new(AtomicBool::new(false));
    window::attach(&window, {
        let checking = checking.clone();
        move |command| {
            let is_check = matches!(command, Command::CheckRepos);
            if !is_check || !checking.swap(true, Ordering::Relaxed) {
                // Fails only once the worker is gone, and then so are we.
                let _ = commands.send(command);
            }
        }
    });
    let weak = window.as_weak();
    std::thread::spawn(move || work(&inbox, folders, &weak, &checking));
    window.run()?;
    Ok(())
}

/// Everything that can be slow happens here, off the UI thread.
fn work(
    inbox: &mpsc::Receiver<Command>,
    folders: Folders,
    window: &Weak<MainWindow>,
    checking: &AtomicBool,
) {
    let login = LoginFile::new(folders.login.clone());
    let client = Client::new(Box::new(login.clone()), None);
    let mut flow = Flow::new(client, folders, login);
    for command in inbox {
        let is_check = matches!(command, Command::CheckRepos);
        flow.handle(command, &mut |view| {
            let _ = window
                .upgrade_in_event_loop(move |window| window::with(|ui| ui.show(&window, view)));
        });
        if is_check {
            checking.store(false, Ordering::Relaxed);
        }
    }
}
