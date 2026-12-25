//! Passphrases that come from somewhere other than the keyboard.

use std::{
    fs::File,
    io::Read,
    process::{Command, Stdio},
};

use vault_session::flow::Secret;
use zeroize::Zeroizing;

use crate::{Args, Result};

/// Longer than any passphrase, so that a wrong file is not read to its end.
const MOST: usize = 64 * 1024;

/// The passphrase or recovery key from where the user said it is, or `None` if
/// they did not.
pub fn given(args: &Args) -> Result<Option<Secret>> {
    if let Some(path) = &args.passphrase_file {
        if path.as_os_str() == "-" {
            return first_line(&mut std::io::stdin().lock(), "standard input").map(Some);
        }
        let place = path.display().to_string();
        let mut file = File::open(path).map_err(|e| format!("{place}: {e}"))?;
        return first_line(&mut file, &place).map(Some);
    }
    match &args.passphrase_command {
        Some(command) => printed_by(command).map(Some),
        None => Ok(None),
    }
}

/// It keeps the terminal, because it may have to ask for something itself.
fn printed_by(line: &str) -> Result<Secret> {
    let (shell, flag) = match cfg!(windows) {
        true => ("cmd", "/C"),
        false => ("sh", "-c"),
    };
    let problem = |e: std::io::Error| format!("The passphrase command did not start: {e}");
    let mut child = Command::new(shell)
        .args([flag, line])
        .stdout(Stdio::piped())
        .spawn()
        .map_err(problem)?;
    let secret = child
        .stdout
        .take()
        .map(|mut out| first_line(&mut out, "the passphrase command"));
    let status = child.wait().map_err(problem)?;
    // What it printed before failing may be anything.
    match (status.success(), secret) {
        (true, Some(secret)) => secret,
        _ => Err(format!("The passphrase command failed ({status}).")),
    }
}

/// The first line only, because `pass` and others keep notes on later ones.
fn first_line(from: &mut dyn Read, place: &str) -> Result<Secret> {
    // Its full size from the start, so that growing leaves no copies behind.
    let mut bytes = Zeroizing::new(vec![0; MOST]);
    let mut len = 0;
    while len < MOST {
        match from.read(&mut bytes[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("{place}: {e}")),
        }
    }
    let line = bytes[..len].split(|b| *b == b'\n').next();
    let line = line.unwrap_or_default();
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    match std::str::from_utf8(line) {
        Ok("") => Err(format!("There is no passphrase in {place}.")),
        Ok(text) => Ok(Zeroizing::new(text.to_owned())),
        Err(_) => Err(format!("What {place} gave is not text.")),
    }
}
