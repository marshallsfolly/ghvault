//! The GHVault desktop app. `flow` decides what to show and never touches the
//! window, so that it can be tested without one.

pub mod flow;
pub mod passphrase;
pub mod storage;
mod view;

#[allow(clippy::all, clippy::pedantic)]
pub mod ui {
    slint::include_modules!();
}
