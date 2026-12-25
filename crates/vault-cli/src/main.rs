use std::process::ExitCode;

use clap::Parser;
use vault_cli::{Args, Terminal, run};
use vault_core::{github::client::Client, login::LoginFile};
use vault_session::{flow::Flow, storage::Folders};

fn main() -> ExitCode {
    let args = Args::parse();
    let Some(folders) = Folders::standard() else {
        eprintln!("This account has no home folder.");
        return ExitCode::FAILURE;
    };
    let login = LoginFile::new(folders.login.clone());
    let client = Client::new(Box::new(login.clone()), None);
    let flow = Flow::new(client, folders, login);
    match run(args, flow, &mut Terminal::default(), &mut std::io::stdout()) {
        Ok(end) => end.into(),
        Err(problem) => {
            eprintln!("{problem}");
            ExitCode::FAILURE
        }
    }
}
