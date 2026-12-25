//! The GHVault desktop app's window. What it does is in `vault-session`.

pub mod browse;
pub mod window;

pub use vault_session::{flow, local, passphrase, storage, transfer};

#[allow(clippy::all, clippy::pedantic)]
pub mod ui {
    slint::include_modules!();
}
