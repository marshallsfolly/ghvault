#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{cell::RefCell, rc::Rc, sync::mpsc};

use slint::{ComponentHandle, Weak};
use vault_app::{
    flow::{Command, Flow},
    passphrase,
    storage::{Folders, save_recovery_key},
    ui::{App, MainWindow},
};
use vault_core::{
    github::{INSTALL_URL, client::Client, pace::Cancel},
    login::LoginFile,
};
use zeroize::Zeroizing;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let folders = Folders::standard().ok_or("this account has no home folder")?;
    let window = MainWindow::new()?;
    let (commands, inbox) = mpsc::channel();
    connect(&window, &commands);

    let weak = window.as_weak();
    std::thread::spawn(move || work(&inbox, folders, &weak));
    commands.send(Command::Start)?;
    window.run()?;
    Ok(())
}

/// Everything that can be slow happens here, off the UI thread.
fn work(inbox: &mpsc::Receiver<Command>, folders: Folders, window: &Weak<MainWindow>) {
    let login = LoginFile::new(folders.login.clone());
    let client = Client::new(Box::new(login.clone()), None);
    let mut flow = Flow::new(client, folders, login);
    for command in inbox {
        flow.handle(command, &mut |view| {
            // Fails only once the window is gone, and then so are we.
            let _ = window.upgrade_in_event_loop(move |window| window.show_view(&view));
        });
    }
}

fn connect(window: &MainWindow, commands: &mpsc::Sender<Command>) {
    let app = window.global::<App>();
    app.set_install_url(INSTALL_URL.into());
    let login = Rc::new(RefCell::new(Cancel::default()));
    let send = |make: fn() -> Command| {
        let commands = commands.clone();
        move || drop(commands.send(make()))
    };
    let send_text = |make: fn(String) -> Command| {
        let commands = commands.clone();
        move |text: slint::SharedString| drop(commands.send(make(text.into())))
    };

    app.on_connect({
        let (commands, login) = (commands.clone(), login.clone());
        move || {
            let cancel = Cancel::default();
            *login.borrow_mut() = cancel.clone();
            drop(commands.send(Command::Connect(cancel)));
        }
    });
    app.on_cancel_connect(move || login.borrow().cancel());
    app.on_list_repos(send(|| Command::ListRepos));
    app.on_choose_repo(send_text(Command::ChooseRepo));
    app.on_create_vault(send_text(|t| Command::CreateVault(Zeroizing::new(t))));
    app.on_recovery_key_saved(send(|| Command::RecoveryKeySaved));
    app.on_unlock(send_text(|t| Command::Unlock(Zeroizing::new(t))));
    app.on_unlock_with_recovery_key(send_text(|t| {
        Command::UnlockWithRecoveryKey(Zeroizing::new(t))
    }));
    app.on_lock(send(|| Command::Lock));
    app.on_change_repo(send(|| Command::ChangeRepo));
    app.on_sign_out(send(|| Command::SignOut));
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
