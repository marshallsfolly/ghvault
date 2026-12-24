//! The GHVault desktop app. `flow` decides what to show and never touches the
//! window, so that it can be tested without one.

pub mod browse;
pub mod flow;
pub mod local;
pub mod passphrase;
pub mod storage;
pub mod transfer;
pub mod window;

#[allow(clippy::all, clippy::pedantic)]
pub mod ui {
    slint::include_modules!();
}
